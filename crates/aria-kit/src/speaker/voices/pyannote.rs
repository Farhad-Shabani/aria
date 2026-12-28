//! A voice track built on a segmentation net.
//!
//! The segmentation model predicts active voices per frame. Each voice is
//! embedded from its active frames; overlapping speech remains mixed audio.
//! Overlapping chunks vote on frame labels. Voiceprints are grouped as they
//! arrive, so labels are available during recording, or all at once for a
//! finished recording.

use std::ops::Range;
use std::time::Duration;

use crate::segmentation::{Activity, ChunkShape, Segmenter};
use crate::speaker::diarizer::name_at_enrolled_threshold;
use crate::speaker::{AnonymousNumbering, Embedder, Label, Profile, normalized};

use super::clustering::cluster;
use super::grid::FrameGrid;
use super::timeline::Timeline;
use super::{Attribution, Merged, Revision, Spoken, Voices};
use crate::audio::{RecordingReader, canonical_samples};
use crate::cancel::CancelToken;

/// How far the track advances between chunks. Every frame is then judged by
/// `chunk / hop` chunks, so halving the hop doubles the cost of the run.
const HOP_SAMPLES: u64 = 32_000;

/// How far short of the newest chunk's end the track answers. Frames there
/// have fewer chunks' votes than the `chunk / hop` they end with, but an
/// answer waiting for all of them comes about 8 s after the speech. On
/// replayed conversations, this lookahead kept accuracy.
const LOOKAHEAD: Duration = Duration::from_secs(2);

/// Drop shorter speech runs and join gaps shorter than MIN_GAP.
const MIN_TURN: f64 = 0.3;
const MIN_GAP: f64 = 0.5;

/// Frames a voice needs inside a chunk before its mask holds enough audio to
/// embed — about half a second, which is what the embedder asks for. Below
/// it the mask comes back unembedded anyway.
const MIN_ACTIVE_FRAMES: usize = 30;

/// The average cosine at which two clusters of a whole recording are one
/// voice. Chosen on 6 meetings, and checked on 10 more.
const WHOLE_THRESHOLD: f32 = 0.35;

/// A voice in a whole recording needs one voiceprint per this many chunks,
/// within [`LEAST_VOICEPRINTS`]. A long recording has more odd ones.
const CHUNKS_PER_VOICEPRINT: usize = 25;
const LEAST_VOICEPRINTS: std::ops::RangeInclusive<usize> = 3..=12;

/// A voiceprint less similar than this to every voice names nobody.
const STRAY_THRESHOLD: f32 = 0.2;

/// Clustering thresholds, adjustable without rerunning model inference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Grouping {
    /// Minimum average cosine similarity for joining masked voiceprints.
    pub threshold: f32,
    /// Minimum cluster size for assigning a label, suppressing isolated bad masks.
    pub least_voiceprints: usize,
}

impl Default for Grouping {
    fn default() -> Self {
        Self {
            threshold: 0.30,
            least_voiceprints: 4,
        }
    }
}

/// One voice as it stands right now, for a caller watching a session settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Standing {
    pub label: Label,
    pub voiceprints: usize,
    /// Whether the cluster has enough voiceprints to assign labels.
    pub eligible: bool,
}

pub struct PyannoteVoices<S, E> {
    segmenter: S,
    embedder: E,
    enrolled: Vec<Profile>,
    grouping: Grouping,
    shape: ChunkShape,
    grid: FrameGrid,
    voices: Vec<Voice>,
    /// The first chunk not yet segmented. Audio before it is spent.
    next_chunk: u64,
    /// Who spoke in each frame, as the overlapping chunks voted.
    timeline: Timeline,
    numbering: AnonymousNumbering,
}

/// Model outputs for one chunk, reusable across clustering threshold sweeps.
pub struct Chunk {
    /// Where the chunk starts, in stream positions.
    pub at: u64,
    /// Which of the chunk's own voices speak in each frame.
    pub frames: Vec<Activity>,
    /// One entry per local voice that held enough audio to embed.
    pub voices: Vec<Voiceprint>,
}

/// What one local voice sounded like, embedded through its own frame mask.
pub struct Voiceprint {
    /// Which of the chunk's voices this is. It names nobody: the same person
    /// is local 0 in one chunk and local 2 in the next.
    pub local: usize,
    pub values: Vec<f32>,
}

/// One voice heard across the recording. When it spoke is the timeline's
/// business.
struct Voice {
    label: Label,
    sum: Vec<f32>,
    count: usize,
}

impl Voice {
    fn enrolled(&self) -> bool {
        matches!(self.label, Label::Enrolled(_))
    }
}

impl<S: Segmenter, E: Embedder> PyannoteVoices<S, E> {
    pub fn new(segmenter: S, embedder: E, enrolled: Vec<Profile>, grouping: Grouping) -> Self {
        let shape = segmenter.shape();
        Self {
            segmenter,
            embedder,
            enrolled,
            grouping,
            grid: FrameGrid::from(&shape),
            shape,
            voices: Vec::new(),
            next_chunk: 0,
            timeline: Timeline::default(),
            numbering: AnonymousNumbering::default(),
        }
    }

    /// The chunk width the net answers on.
    pub fn shape(&self) -> &ChunkShape {
        &self.shape
    }

    /// How far the track advances between chunks. Together with the shape it
    /// fixes where every chunk sits, so a caller keeping chunks across runs
    /// can tell whether the ones it kept still describe this track.
    pub fn hop(&self) -> u64 {
        HOP_SAMPLES
    }

    /// Whether a chunk still stands at [`Self::next_chunk`].
    ///
    /// While capture runs, only a whole one — a short read then means audio
    /// is still on its way. Once it ends, whatever is left is the last
    /// chunk there will ever be, and reading it is the only chance.
    fn has_chunk(&self, recording: &RecordingReader) -> bool {
        match recording.reached_end() {
            true => self.next_chunk < recording.held_to(),
            false => recording.held_to() >= self.next_chunk + self.shape.samples as u64,
        }
    }

    /// The chunk at [`Self::next_chunk`], padded with silence when the
    /// recording ended inside it. `None` when it cannot be read at all.
    ///
    /// A short read has two causes and they are not alike. At the end of a
    /// finished recording there is simply no more audio, and the net reads a
    /// fixed width or nothing, so silence completes it honestly. Anywhere
    /// else it means the release floor slipped: audio nobody can read back
    /// is gone, and that is a fault rather than an ending.
    fn chunk_audio(&self, recording: &RecordingReader, chunk: Range<u64>) -> Option<Vec<f32>> {
        let from = chunk.start;
        let audio = recording.span(chunk);
        if audio.len() == self.shape.samples {
            return Some(audio.to_vec());
        }
        if !recording.reached_end() {
            tracing::warn!(
                wanted = self.shape.samples,
                got = audio.len(),
                lost_samples = self.shape.samples - audio.len(),
                from,
                "audio was released before the voice track read it; \
                 this stretch will have no speaker"
            );
            return None;
        }
        let mut padded = audio.to_vec();
        padded.resize(self.shape.samples, 0.0);
        Some(padded)
    }

    /// The next chunk the net can read, `None` once the recording holds no
    /// more. A chunk that cannot be read is skipped rather than ending the
    /// walk: its audio is spent either way.
    pub fn hear(&mut self, recording: &RecordingReader) -> Option<Chunk> {
        while self.has_chunk(recording) {
            let at = self.next_chunk;
            let span = at..at + self.shape.samples as u64;
            self.next_chunk += HOP_SAMPLES;

            let Some(audio) = self.chunk_audio(recording, span) else {
                continue;
            };
            let frames = match self.segmenter.segment(&audio) {
                Ok(frames) => frames,
                Err(error) => {
                    tracing::warn!(
                        error = %crate::primitives::error_chain(&error),
                        "speech segmentation failed"
                    );
                    continue;
                }
            };
            let voices = (0..self.shape.speakers)
                .filter(|&local| {
                    frames.iter().filter(|frame| frame.speaks(local)).count() >= MIN_ACTIVE_FRAMES
                })
                .filter_map(|local| {
                    let heard = masked(&audio, &frames, local, &self.grid);
                    match self.embedder.embed(&heard) {
                        Ok(values) => values.map(|values| Voiceprint { local, values }),
                        Err(error) => {
                            tracing::warn!(
                                error = %crate::primitives::error_chain(&error),
                                "speaker embedding failed"
                            );
                            None
                        }
                    }
                })
                .collect();
            return Some(Chunk { at, frames, voices });
        }
        None
    }

    /// Places every voiceprint one chunk held, then folds any voices they
    /// proved to be one.
    pub fn group(&mut self, chunk: &Chunk) -> Revision {
        let named_before = self.named_voices();
        let at = self.grid.at(chunk.at);
        self.timeline.judge(at, &chunk.frames);

        // Held by label, not index: the merge below shifts indices.
        let mut concurrent: Vec<Label> = Vec::new();
        for voiceprint in &chunk.voices {
            let placed = self.place(&voiceprint.values, &concurrent);
            self.timeline
                .vote(placed, at, &chunk.frames, voiceprint.local);
            concurrent.push(self.voices[placed].label.clone());
        }
        // After the chunk, not inside it: merging between placements would
        // fuse two voices this chunk is about to prove distinct.
        let mut revision = self.merge(&concurrent);
        revision.named = self
            .named_voices()
            .into_iter()
            .filter(|label| !named_before.contains(label))
            .collect();
        revision
    }

    /// Groups every chunk of a finished recording at once, in place of
    /// [`Self::group`] for each. It finds voices better, because it judges an
    /// early voiceprint beside later ones. Returns `false`, and names nobody,
    /// once `cancel` fires.
    pub fn group_whole(&mut self, chunks: &[Chunk], cancel: &CancelToken) -> bool {
        let heard: Vec<(&Chunk, &Voiceprint)> = chunks
            .iter()
            .flat_map(|chunk| chunk.voices.iter().map(move |voice| (chunk, voice)))
            .collect();
        let prints: Vec<&[f32]> = heard
            .iter()
            .map(|(_, voice)| voice.values.as_slice())
            .collect();
        let Some(clusters) = cluster(&prints, WHOLE_THRESHOLD, cancel) else {
            return false;
        };
        let least = (chunks.len() / CHUNKS_PER_VOICEPRINT)
            .clamp(*LEAST_VOICEPRINTS.start(), *LEAST_VOICEPRINTS.end());
        let voice_of = self.people(&prints, &clusters, least);

        for chunk in chunks {
            self.timeline.judge(self.grid.at(chunk.at), &chunk.frames);
        }
        for ((chunk, print), voice) in heard.iter().zip(voice_of) {
            if let Some(voice) = voice {
                self.timeline
                    .vote(voice, self.grid.at(chunk.at), &chunk.frames, print.local);
            }
        }
        // Every voice kept here is a person already.
        self.grouping.least_voiceprints = 1;
        true
    }

    /// Opens a voice for each cluster that is an enrolled person's, has at
    /// least `least` voiceprints, or is as large as the largest. Returns the
    /// voice of each voiceprint. One in a smaller cluster goes to the voice it
    /// is most like, or to nobody.
    fn people(
        &mut self,
        prints: &[&[f32]],
        clusters: &[usize],
        least: usize,
    ) -> Vec<Option<usize>> {
        let mut centroids: Vec<(Vec<f32>, usize)> = Vec::new();
        for (&cluster, print) in clusters.iter().zip(prints) {
            if cluster == centroids.len() {
                centroids.push((vec![0.0; print.len()], 0));
            }
            let (sum, count) = &mut centroids[cluster];
            for (sum, value) in sum.iter_mut().zip(*print) {
                *sum += value;
            }
            *count += 1;
        }
        let largest = centroids.iter().map(|(_, count)| *count).max().unwrap_or(0);
        let mut directions = Vec::new();
        let voices: Vec<Option<usize>> = centroids
            .iter()
            .map(|(sum, count)| {
                let direction = normalized(sum.clone())?;
                let label = match name_at_enrolled_threshold(&self.enrolled, &direction) {
                    Some(name) => Label::Enrolled(name.clone()),
                    None if *count >= least.min(largest) => self.numbering.issue(),
                    None => return None,
                };
                // Two clusters of one enrolled person are that person.
                let known = self.voices.iter().position(|voice| voice.label == label);
                let voice = known.unwrap_or_else(|| self.open(label, sum));
                directions.push((voice, direction));
                Some(voice)
            })
            .collect();
        clusters
            .iter()
            .zip(prints)
            .map(|(&cluster, print)| {
                voices[cluster].or_else(|| {
                    directions
                        .iter()
                        .map(|(voice, direction)| (*voice, alike(direction, 1, print, 1)))
                        .max_by(|a, b| a.1.total_cmp(&b.1))
                        .filter(|(_, similarity)| *similarity >= STRAY_THRESHOLD)
                        .map(|(voice, _)| voice)
                })
            })
            .collect()
    }

    fn named_voices(&self) -> Vec<Label> {
        self.voices
            .iter()
            .zip(self.eligible())
            .filter(|(_, eligible)| *eligible)
            .map(|(voice, _)| voice.label.clone())
            .collect()
    }

    /// The voice this voiceprint belongs to: an enrolled person, the voice
    /// it is most alike above the threshold, or a new one.
    ///
    /// `concurrent` excludes already placed voices from cluster matching.
    /// An enrolled-profile match takes precedence over this exclusion.
    fn place(&mut self, voiceprint: &[f32], concurrent: &[Label]) -> usize {
        if let Some(name) = name_at_enrolled_threshold(&self.enrolled, voiceprint) {
            let label = Label::Enrolled(name.clone());
            return match self.voices.iter().position(|voice| voice.label == label) {
                Some(index) => self.absorb(index, voiceprint),
                None => self.open(label, voiceprint),
            };
        }
        let nearest = self
            .voices
            .iter()
            .enumerate()
            .filter(|(_, voice)| !concurrent.contains(&voice.label))
            .map(|(index, voice)| (index, alike(&voice.sum, voice.count, voiceprint, 1)))
            .reduce(|best, candidate| {
                if candidate.1 > best.1 {
                    candidate
                } else {
                    best
                }
            });
        if let Some((index, similarity)) = nearest
            && similarity >= self.grouping.threshold
        {
            return self.absorb(index, voiceprint);
        }
        let label = self.numbering.issue();
        self.open(label, voiceprint)
    }

    /// Adds a voiceprint to a voice already heard.
    fn absorb(&mut self, index: usize, voiceprint: &[f32]) -> usize {
        let voice = &mut self.voices[index];
        for (sum, value) in voice.sum.iter_mut().zip(voiceprint) {
            *sum += value;
        }
        voice.count += 1;
        index
    }

    fn open(&mut self, label: Label, voiceprint: &[f32]) -> usize {
        self.voices.push(Voice {
            label,
            sum: voiceprint.to_vec(),
            count: 1,
        });
        self.timeline.open_voice();
        self.voices.len() - 1
    }

    /// Joins voices that have drifted into one another, keeping the label
    /// that was heard first. Absorbing a voiceprint moves a voice, so this
    /// runs after every chunk — it is over voices, of which a meeting holds
    /// a handful, not over voiceprints.
    fn merge(&mut self, concurrent: &[Label]) -> Revision {
        let mut revision = Revision::default();
        while let Some((keeper, absorbed)) = self.closest_pair(concurrent) {
            self.timeline.absorb(keeper, absorbed);
            let taken = self.voices.remove(absorbed);
            revision.merges.push(Merged {
                from: taken.label.clone(),
                into: self.voices[keeper].label.clone(),
            });
            let voice = &mut self.voices[keeper];
            for (sum, value) in voice.sum.iter_mut().zip(&taken.sum) {
                *sum += value;
            }
            voice.count += taken.count;
        }
        revision
    }

    /// The two most alike voices, when they are alike enough to be one and
    /// nothing proves them apart. The earlier-heard of the pair is the keeper.
    fn closest_pair(&self, concurrent: &[Label]) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize, f32)> = None;
        for a in 0..self.voices.len() {
            for b in a + 1..self.voices.len() {
                if self.apart(a, b, concurrent) {
                    continue;
                }
                let similarity = alike(
                    &self.voices[a].sum,
                    self.voices[a].count,
                    &self.voices[b].sum,
                    self.voices[b].count,
                );
                if best.is_none_or(|(_, _, top)| similarity > top) {
                    best = Some((a, b, similarity));
                }
            }
        }
        best.filter(|(_, _, similarity)| *similarity >= self.grouping.threshold)
            .map(|(a, b, _)| (a, b))
    }

    /// Prevents merges between voices placed in this chunk or carrying
    /// different enrolled names.
    fn apart(&self, a: usize, b: usize, concurrent: &[Label]) -> bool {
        let (a, b) = (&self.voices[a], &self.voices[b]);
        let overlapped = concurrent.contains(&a.label) && concurrent.contains(&b.label);
        overlapped || (a.enrolled() && b.enrolled())
    }

    /// Every voice the track is holding, in the order they were first heard.
    ///
    /// A caller sweeping [`Grouping`] reads this after each chunk to watch a
    /// session settle: how many people the track believes in, and how long
    /// it took to stop changing its mind.
    pub fn heard_so_far(&self) -> Vec<Standing> {
        self.voices
            .iter()
            .map(|voice| Standing {
                label: voice.label.clone(),
                voiceprints: voice.count,
                eligible: voice.count >= self.grouping.least_voiceprints,
            })
            .collect()
    }

    /// Which voices are heard often enough to be people, by position.
    fn eligible(&self) -> Vec<bool> {
        self.voices
            .iter()
            .map(|voice| voice.count >= self.grouping.least_voiceprints)
            .collect()
    }
}

impl<S: Segmenter, E: Embedder> PyannoteVoices<S, E> {
    /// The highest "Speaker N" this track has issued, named or not. Merges
    /// never reuse a number.
    pub fn numbers_issued(&self) -> u32 {
        self.numbering.issued()
    }

    /// The earliest stream position this track still needs. Its reader may
    /// release everything before it, and nothing before it can be re-read.
    pub fn retained_from(&self) -> u64 {
        self.next_chunk
    }

    /// Where the track's answers reach. A span ending before it may be
    /// asked about.
    pub fn answers_to(&self) -> u64 {
        let heard_to = self.grid.start(self.timeline.len());
        heard_to
            .saturating_sub(canonical_samples(LOOKAHEAD))
            .max(self.next_chunk)
    }

    /// Gives up on the audio before `position` and starts the next chunk
    /// there.
    ///
    /// The stretch skipped ends up with no speaker, which is what a track too
    /// far behind to read it would produce anyway. Not aligned to the hop:
    /// the timeline is indexed off absolute positions, so a new origin costs
    /// nothing but the chunks that were never read.
    pub fn skip_to(&mut self, position: u64) {
        self.next_chunk = self.next_chunk.max(position);
    }

    /// The timeline this track would draw if nobody asked it about spans:
    /// every stretch it heard a voice in, in order. Stretches of two voices
    /// at once appear once per voice.
    ///
    /// Nothing in the product reads this; the diarization bench scores it.
    pub fn turns(&self) -> Vec<Spoken> {
        // Runs of frames, per voice, with short silences closed and short
        // runs dropped — the shape a listener would call a turn.
        let eligible = self.eligible();
        let gap = self.grid.frames(MIN_GAP);
        let least = self.grid.frames(MIN_TURN);
        let mut spoken: Vec<Spoken> = self
            .timeline
            .runs(&eligible, gap, least)
            .into_iter()
            .map(|(voice, run)| Spoken {
                span: self.grid.start(run.start)..self.grid.start(run.end),
                speaker: self.voices[voice].label.clone(),
            })
            .collect();
        spoken.sort_by_key(|turn| turn.span.start);
        spoken
    }
}

impl<S: Segmenter, E: Embedder> Voices for PyannoteVoices<S, E> {
    fn attribute(&self, spans: &[Range<u64>]) -> Vec<Attribution> {
        let eligible = self.eligible();
        let everyone = vec![true; self.voices.len()];
        // No chunk still to come covers a frame before this one.
        let heard_for_good = self.grid.at(self.next_chunk);
        spans
            .iter()
            .map(|span| {
                // A span belongs to the voice holding the most of its frames,
                // named or not: a voice not yet named may be a new speaker.
                let opens = self.grid.at(span.start);
                let closes = self.grid.at(span.end).max(opens + 1);
                let mut held = vec![0_usize; self.voices.len()];
                for frame in opens..closes {
                    for voice in self.timeline.speakers_in(frame, &everyone) {
                        held[voice] += 1;
                    }
                }
                let holder = held
                    .into_iter()
                    .enumerate()
                    .filter(|(_, frames)| *frames > 0)
                    .max_by_key(|(_, frames)| *frames);
                match holder {
                    Some((voice, _)) if eligible[voice] => {
                        Attribution::Named(self.voices[voice].label.clone())
                    }
                    Some(_) => Attribution::Pending,
                    None if closes > heard_for_good => Attribution::Pending,
                    None => Attribution::Unnamed,
                }
            })
            .collect()
    }
}

/// Concatenates frames where `local` is active. Other voices in those frames remain.
fn masked(chunk: &[f32], frames: &[Activity], local: usize, grid: &FrameGrid) -> Vec<f32> {
    frames
        .iter()
        .enumerate()
        .filter(|(_, frame)| frame.speaks(local))
        .flat_map(|(frame, _)| {
            let heard = grid.window(frame);
            let from = heard.start.min(chunk.len());
            let to = heard.end.min(chunk.len());
            chunk[from..to].iter().copied()
        })
        .collect()
}

/// Average cosine between every voiceprint of one voice and every voiceprint
/// of another. With unit vectors that is the dot of the sums over the
/// product of the counts.
///
/// Unlike normalized centroid cosine, this also reflects cluster cohesion.
fn alike(a: &[f32], a_count: usize, b: &[f32], b_count: usize) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    dot / (a_count * b_count) as f32
}

/// Scripted nets, so a test can say what the graphs would have answered.
#[cfg(test)]
mod testing {
    use crate::segmentation::SegmentationError;
    use crate::speaker::SpeakerError;

    use super::*;

    /// A segmenter reading from a script rather than a graph, one chunk per
    /// call. The real one is an ONNX session; what is under test here is
    /// what the track does with its answers.
    pub(super) struct ScriptedSegmenter {
        chunks: std::vec::IntoIter<Vec<Activity>>,
        /// Chunk width. Equal to the hop leaves chunks edge to edge; wider
        /// makes them overlap, which is what the real grid does.
        samples: usize,
    }

    /// Samples per frame in the scripted grid.
    pub(super) const SCRIPTED_SHIFT: usize = 320;

    impl Segmenter for ScriptedSegmenter {
        fn shape(&self) -> ChunkShape {
            ChunkShape {
                samples: self.samples,
                frame_shift: SCRIPTED_SHIFT,
                frame_size: SCRIPTED_SHIFT,
                speakers: 3,
            }
        }

        fn segment(&mut self, _chunk: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            Ok(self.chunks.next().unwrap_or_default())
        }
    }

    /// An embedder that answers with the next scripted voiceprint. Two
    /// identical vectors are one person; orthogonal ones are two.
    pub(super) struct ScriptedEmbedder {
        voiceprints: std::vec::IntoIter<[f32; 2]>,
    }

    impl Embedder for ScriptedEmbedder {
        fn embed(&mut self, _window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
            Ok(self.voiceprints.next().map(Vec::from))
        }

        fn dimension(&self) -> usize {
            2
        }
    }

    /// A track whose net and embedder both read from a script: one chunk of
    /// frames and one voiceprint per entry, in lockstep.
    pub(super) fn track(
        chunks: Vec<Vec<Activity>>,
        voiceprints: Vec<[f32; 2]>,
    ) -> PyannoteVoices<ScriptedSegmenter, ScriptedEmbedder> {
        track_of(HOP_SAMPLES as usize, chunks, voiceprints)
    }

    /// The same, under grouping rules other than the shipped ones.
    pub(super) fn track_with(
        grouping: Grouping,
        chunks: Vec<Vec<Activity>>,
        voiceprints: Vec<[f32; 2]>,
    ) -> PyannoteVoices<ScriptedSegmenter, ScriptedEmbedder> {
        let mut voices = track_of(HOP_SAMPLES as usize, chunks, voiceprints);
        voices.grouping = grouping;
        voices
    }

    /// The same, over chunks `samples` wide.
    pub(super) fn track_of(
        samples: usize,
        chunks: Vec<Vec<Activity>>,
        voiceprints: Vec<[f32; 2]>,
    ) -> PyannoteVoices<ScriptedSegmenter, ScriptedEmbedder> {
        PyannoteVoices::new(
            ScriptedSegmenter {
                chunks: chunks.into_iter(),
                samples,
            },
            ScriptedEmbedder {
                voiceprints: voiceprints.into_iter(),
            },
            Vec::new(),
            Grouping::default(),
        )
    }

    /// What every track here is built with, so a changed default moves the
    /// tests with it rather than leaving them asserting an old number.
    pub(super) fn min_voiceprints() -> usize {
        Grouping::default().least_voiceprints
    }

    /// Walks everything the recording holds, the way the track's own thread
    /// does. The tests are about what grouping decides, not about pacing.
    pub(super) fn hear_all<S: Segmenter, E: Embedder>(
        voices: &mut PyannoteVoices<S, E>,
        recording: &RecordingReader,
    ) -> Revision {
        let mut revision = Revision::default();
        while let Some(chunk) = voices.hear(recording) {
            let heard = voices.group(&chunk);
            revision.merges.extend(heard.merges);
            revision.named.extend(heard.named);
        }
        revision
    }

    /// A chunk in which `local` speaks throughout and nobody else does.
    pub(super) fn alone(local: usize) -> Vec<Activity> {
        vec![Activity::SILENT.speaking(local); MIN_ACTIVE_FRAMES * 2]
    }

    /// A finished recording of `chunks` whole chunks. Filled here because
    /// `held_to()` reports what a reader has taken, and in a session the walk's
    /// own `fill_through` pulls it forward.
    pub(super) fn recording_of(chunks: usize) -> RecordingReader {
        let mut recording =
            RecordingReader::from_samples(&vec![0.1; chunks * HOP_SAMPLES as usize]);
        recording.fill().expect("the pushed recording is whole");
        recording
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::speaker::voices::testing::frames;
    use crate::speaker::{Role, enrolled_voice};

    #[test]
    fn overlapping_chunks_judge_the_same_frame_more_than_once() {
        // Chunks twice the hop, so the back half of each is judged again by
        // the next. Every other test runs them edge to edge, which never
        // exercises the counting `speakers_in` reads.
        let width = HOP_SAMPLES as usize * 2;
        let per_chunk = width / SCRIPTED_SHIFT;
        let heard = min_voiceprints() + 1;
        let speaking = vec![Activity::SILENT.speaking(0); per_chunk];
        let mut voices = track_of(width, vec![speaking; heard], vec![[1.0, 0.0]; heard]);
        hear_all(&mut voices, &recording_of(heard));

        // Two judgements hearing one voice each is still one speaker.
        let overlap = per_chunk / 2;
        let named = voices.timeline.speakers_in(overlap, &voices.eligible());
        assert_eq!(named.len(), 1, "the overlap named more than one voice");
    }

    #[test]
    fn a_track_told_to_skip_ahead_never_asks_for_the_audio_behind_it() {
        let recording = recording_of(4);
        let mut voices = track(
            Vec::from([alone(0), alone(0)]),
            Vec::from([[1.0, 0.0], [1.0, 0.0]]),
        );

        voices.skip_to(HOP_SAMPLES * 2);
        let mut heard = Vec::new();
        while let Some(chunk) = voices.hear(&recording) {
            heard.push(chunk.at);
        }

        assert_eq!(heard, [HOP_SAMPLES * 2, HOP_SAMPLES * 3]);
    }

    #[test]
    fn skipping_backwards_does_nothing() {
        let mut voices = track(Vec::new(), Vec::new());
        voices.skip_to(HOP_SAMPLES * 3);

        voices.skip_to(HOP_SAMPLES);

        assert_eq!(voices.retained_from(), HOP_SAMPLES * 3);
    }

    fn whole(
        voiceprints: Vec<[f32; 2]>,
        enrolled: Vec<Profile>,
    ) -> PyannoteVoices<ScriptedSegmenter, ScriptedEmbedder> {
        let recording = recording_of(voiceprints.len());
        let mut voices = track(vec![alone(0); voiceprints.len()], voiceprints);
        voices.enrolled = enrolled;
        let chunks: Vec<_> = std::iter::from_fn(|| voices.hear(&recording)).collect();
        assert!(voices.group_whole(&chunks, &CancelToken::never()));
        voices
    }

    fn speakers(voices: &impl Voices, chunks: usize) -> Vec<Option<String>> {
        let spans: Vec<_> = (0..chunks as u64)
            .map(|chunk| chunk * HOP_SAMPLES..(chunk + 1) * HOP_SAMPLES)
            .collect();
        voices
            .attribute(&spans)
            .into_iter()
            .map(|answer| answer.into_label().map(|label| label.to_string()))
            .collect()
    }

    #[test]
    fn a_whole_recording_names_every_voice_from_its_first_word() {
        let (one, other) = ([1.0, 0.0], [0.0, 1.0]);
        let voices = whole(vec![one, other, one, other, one, other], Vec::new());

        let heard = speakers(&voices, 6);

        assert_eq!(heard[0].as_deref(), Some("Speaker 1"));
        assert_eq!(heard[1].as_deref(), Some("Speaker 2"));
        assert_eq!(heard[4], heard[0]);
        assert_eq!(heard[5], heard[1]);
    }

    #[test]
    fn a_rare_voiceprint_joins_the_voice_it_is_like_or_nobody() {
        let one = [1.0, 0.0];
        let like_one = [0.3, 0.954];
        let voices = whole(vec![one, one, one, one, like_one], Vec::new());
        assert_eq!(speakers(&voices, 5)[4].as_deref(), Some("Speaker 1"));

        let unlike = [0.0, 1.0];
        let voices = whole(vec![one, one, one, one, unlike], Vec::new());
        assert_eq!(speakers(&voices, 5)[4], None);
    }

    #[test]
    fn a_whole_recording_too_short_for_a_rule_still_names_its_voice() {
        let voices = whole(vec![[1.0, 0.0]], Vec::new());
        assert_eq!(speakers(&voices, 1)[0].as_deref(), Some("Speaker 1"));
    }

    #[test]
    fn a_whole_recording_names_an_enrolled_voice() {
        let maya = enrolled_voice("Maya", Role::Guest, vec![0.0, 1.0]);
        let voices = whole(vec![[1.0, 0.0], [0.1, 0.995], [1.0, 0.0]], vec![maya]);
        assert_eq!(speakers(&voices, 3)[1].as_deref(), Some("Maya"));
    }

    #[test]
    fn two_voiceprints_alike_enough_are_one_voice() {
        let recording = recording_of(2);
        let mut voices = track(
            Vec::from([alone(0), alone(0)]),
            Vec::from([[1.0, 0.0], [1.0, 0.0]]),
        );
        assert!(!hear_all(&mut voices, &recording).revised());
        assert_eq!(voices.voices.len(), 1);
    }

    #[test]
    fn a_voiceprint_matching_nothing_opens_a_voice_and_revises_nothing() {
        let recording = recording_of(2);
        let mut voices = track(
            Vec::from([alone(0), alone(0)]),
            Vec::from([[1.0, 0.0], [0.0, 1.0]]),
        );
        // A voice nobody had attributed becoming attributed changes no
        // label already written, so there is nothing to rewrite.
        assert!(!hear_all(&mut voices, &recording).revised());
        assert_eq!(voices.voices.len(), 2);
        assert_eq!(voices.voices[0].label, Label::Anonymous(1));
        assert_eq!(voices.voices[1].label, Label::Anonymous(2));
    }

    #[test]
    fn an_enrolled_voice_opens_its_own_voice_beside_an_anonymous_one() {
        let recording = recording_of(2);
        let mut voices = track(
            Vec::from([alone(0), alone(0)]),
            Vec::from([[1.0, 0.0], [0.0, 1.0]]),
        );
        let alex = crate::speaker::enrolled_voice(
            "alex",
            crate::speaker::Role::Guest,
            Vec::from([0.0, 1.0]),
        );
        voices.enrolled = Vec::from([alex.clone()]);

        hear_all(&mut voices, &recording);

        let live: Vec<&Label> = voices.voices.iter().map(|voice| &voice.label).collect();
        assert_eq!(live, [&Label::Anonymous(1), &Label::Enrolled(alex.name)]);
    }

    #[test]
    fn voices_that_drift_together_merge_and_the_earlier_name_survives() {
        let recording = recording_of(3);
        // Apart on arrival; the third voiceprint drags the first around
        // until the two are one.
        let mut voices = track(
            Vec::from([alone(0), alone(0), alone(0)]),
            Vec::from([[1.0, 0.0], [0.17365, 0.98481], [0.5, 0.86603]]),
        );
        let revision = hear_all(&mut voices, &recording);
        assert!(revision.revised());
        assert_eq!(revision.merges[0].from, Label::Anonymous(2));
        assert_eq!(revision.merges[0].into, Label::Anonymous(1));
        assert_eq!(voices.voices.len(), 1);
        assert_eq!(voices.voices[0].label, Label::Anonymous(1));
    }

    #[test]
    fn a_merged_number_is_retired_rather_than_handed_to_the_next_voice() {
        let recording = recording_of(6);
        // Three voices apart on arrival. The fourth and fifth drag the first
        // onto the second until they merge, which drops the second from the
        // list; the sixth is a voice nobody has heard.
        let mut voices = track(
            Vec::from([alone(0), alone(0), alone(0), alone(0), alone(0), alone(0)]),
            Vec::from([
                [1.0, 0.0],
                [-0.1736, 0.9848],
                [-0.766, -0.643],
                [0.643, 0.766],
                [0.342, 0.940],
                [0.9, -0.436],
            ]),
        );
        let revision = hear_all(&mut voices, &recording);
        assert_eq!(revision.merges[0].from, Label::Anonymous(2));

        let live: Vec<&Label> = voices.voices.iter().map(|voice| &voice.label).collect();
        // Numbering from the list's length would call the newcomer Speaker 3,
        // a label still in use.
        assert_eq!(
            live,
            [
                &Label::Anonymous(1),
                &Label::Anonymous(3),
                &Label::Anonymous(4)
            ]
        );
    }

    #[test]
    fn a_span_takes_the_voice_that_owned_the_most_of_it() {
        // Each voice speaks for long enough to clear the floor below which a
        // voice names nothing.
        let half = min_voiceprints();
        let recording = recording_of(half * 2);
        let mut voiceprints = vec![[1.0, 0.0]; half];
        voiceprints.extend(vec![[0.0, 1.0]; half]);
        let mut voices = track(vec![alone(0); half * 2], voiceprints);
        hear_all(&mut voices, &recording);

        let turn = HOP_SAMPLES * half as u64;
        let named = voices.attribute(&Vec::from([0..turn, turn..turn * 2]));
        assert_eq!(
            named,
            Vec::from([
                Attribution::Named(Label::Anonymous(1)),
                Attribution::Named(Label::Anonymous(2))
            ])
        );
    }

    #[test]
    fn the_chunk_that_lets_a_voice_name_audio_reports_it_once() {
        let heard = min_voiceprints() + 1;
        let recording = recording_of(heard);
        let mut voices = track(vec![alone(0); heard], vec![[1.0, 0.0]; heard]);

        let named: Vec<Vec<Label>> = std::iter::from_fn(|| voices.hear(&recording))
            .collect::<Vec<_>>()
            .iter()
            .map(|chunk| voices.group(chunk).named)
            .collect();

        let mut expected = vec![Vec::new(); heard];
        expected[min_voiceprints() - 1] = Vec::from([Label::Anonymous(1)]);
        assert_eq!(named, expected);
    }

    #[test]
    fn a_voice_heard_too_few_times_names_nothing() {
        let brief = min_voiceprints() - 1;
        let recording = recording_of(brief);
        let mut voices = track(vec![alone(0); brief], vec![[1.0, 0.0]; brief]);
        hear_all(&mut voices, &recording);

        // One bad mask opens a voice, and nothing merges a singleton away.
        // It stays in the list, and stays out of the transcript.
        assert_eq!(voices.voices.len(), 1);
        let whole = 0..HOP_SAMPLES * brief as u64;
        let named = voices.attribute(&[whole]);
        assert_eq!(named, Vec::from([Attribution::Pending]));
        assert!(voices.turns().is_empty());
    }

    #[test]
    fn lowering_the_bar_lets_a_rare_voice_name_its_audio() {
        // The same run as above, under a grouping that asks for less. This
        // is the knob a sweep turns, so it has to reach the answer.
        let brief = min_voiceprints() - 1;
        let recording = recording_of(brief);
        let mut voices = track_with(
            Grouping {
                least_voiceprints: brief,
                ..Grouping::default()
            },
            vec![alone(0); brief],
            vec![[1.0, 0.0]; brief],
        );
        hear_all(&mut voices, &recording);

        let whole = 0..HOP_SAMPLES * brief as u64;
        let named = voices.attribute(&[whole]);
        assert_eq!(named, Vec::from([Attribution::Named(Label::Anonymous(1))]));
    }

    #[test]
    fn a_threshold_nothing_can_reach_gives_every_chunk_its_own_voice() {
        let heard = min_voiceprints();
        let recording = recording_of(heard);
        // Voiceprints alike enough that the default would fold them into one.
        let mut voices = track_with(
            Grouping {
                threshold: 1.1,
                ..Grouping::default()
            },
            vec![alone(0); heard],
            vec![[1.0, 0.0]; heard],
        );
        hear_all(&mut voices, &recording);

        assert_eq!(voices.voices.len(), heard, "no two of them could join");
        assert!(
            voices.heard_so_far().iter().all(|voice| !voice.eligible),
            "and none is heard often enough to be written"
        );
    }

    #[test]
    fn the_stretch_after_the_last_whole_chunk_is_still_read() {
        let whole = min_voiceprints();
        // A recording that stops a third of the way into one more chunk.
        let tail = HOP_SAMPLES as usize / 3;
        let mut recording =
            RecordingReader::from_samples(&vec![0.1; whole * HOP_SAMPLES as usize + tail]);
        recording.fill().expect("the pushed recording is whole");

        let mut voices = track(vec![alone(0); whole + 1], vec![[1.0, 0.0]; whole + 1]);
        hear_all(&mut voices, &recording);

        // Waiting for a whole chunk that will never arrive leaves the last
        // stretch unheard, and the paragraphs over it unnamed.
        assert!(
            voices.retained_from() >= recording.held_to(),
            "the track stopped at {} with {} recorded",
            voices.retained_from(),
            recording.held_to()
        );
    }

    #[test]
    fn a_span_past_the_tracks_reach_waits_for_it() {
        let heard = min_voiceprints();
        let recording = recording_of(heard);
        let mut voices = track(vec![alone(0); heard], vec![[1.0, 0.0]; heard]);
        hear_all(&mut voices, &recording);
        // The track heard nothing there, so it says nothing rather than guess.
        let past = HOP_SAMPLES * 100..HOP_SAMPLES * 101;
        let named = voices.attribute(std::slice::from_ref(&past));
        assert_eq!(named, Vec::from([Attribution::Pending]));
    }

    #[test]
    fn a_span_a_voice_not_yet_named_holds_waits_for_it() {
        // A named voice, then a newcomer still short of the bar. The span
        // reaches back into the named voice, but the newcomer holds most of it.
        let named = min_voiceprints();
        let chunks = named + 2;
        let recording = recording_of(chunks);
        let mut voiceprints = vec![[1.0, 0.0]; named];
        voiceprints.extend([[0.0, 1.0]; 2]);
        let mut voices = track(vec![alone(0); chunks], voiceprints);
        hear_all(&mut voices, &recording);

        let span = HOP_SAMPLES * (named as u64 - 1)..HOP_SAMPLES * chunks as u64;
        assert_eq!(voices.attribute(&[span]), [Attribution::Pending]);
    }

    #[test]
    fn heard_audio_nobody_speaks_in_is_left_unnamed() {
        let named = min_voiceprints();
        let recording = recording_of(named + 1);
        let mut chunks = vec![alone(0); named];
        chunks.push(vec![Activity::SILENT; MIN_ACTIVE_FRAMES * 2]);
        let mut voices = track(chunks, vec![[1.0, 0.0]; named]);
        hear_all(&mut voices, &recording);

        let quiet = HOP_SAMPLES * named as u64..HOP_SAMPLES * (named as u64 + 1);
        assert_eq!(voices.attribute(&[quiet]), [Attribution::Unnamed]);
    }

    #[test]
    fn answers_reach_short_of_the_newest_chunks_end() {
        let chunk = 5 * HOP_SAMPLES as usize;
        let frames = chunk / SCRIPTED_SHIFT;
        let recording = recording_of(5);
        let mut voices = track_of(
            chunk,
            vec![vec![Activity::SILENT.speaking(0); frames]],
            vec![[1.0, 0.0]],
        );
        let heard = voices.hear(&recording).expect("one whole chunk");
        voices.group(&heard);

        assert_eq!(
            voices.answers_to(),
            chunk as u64 - canonical_samples(LOOKAHEAD),
            "past the next chunk's start, which only bounds what can't change"
        );
        assert!(voices.answers_to() > voices.retained_from());
    }

    #[test]
    fn a_voice_too_brief_to_embed_is_left_alone() {
        let recording = recording_of(1);
        let brief = vec![Activity::SILENT.speaking(0); MIN_ACTIVE_FRAMES - 1];
        let mut voices = track(Vec::from([brief]), Vec::from([[1.0, 0.0]]));
        hear_all(&mut voices, &recording);
        assert!(voices.voices.is_empty());
    }

    /// A grid of `shift`-wide frames whose receptive field is `size` wide.
    fn grid(shift: usize, size: usize) -> FrameGrid {
        FrameGrid::from(&ChunkShape {
            samples: 8,
            frame_shift: shift,
            frame_size: size,
            speakers: 3,
        })
    }

    #[test]
    fn only_a_voices_own_frames_reach_the_embedder() {
        let chunk: Vec<f32> = (0..8).map(|sample| sample as f32).collect();
        let heard = masked(&chunk, &frames(&[&[], &[0], &[1], &[0]]), 0, &grid(2, 2));
        assert_eq!(heard, Vec::from([2.0, 3.0, 6.0, 7.0]));
    }

    #[test]
    fn a_frame_reaches_past_its_own_shift_and_masks_from_the_middle() {
        let chunk: Vec<f32> = (0..8).map(|sample| sample as f32).collect();
        // Frames step by 2 but answer for 4 samples, so frame 1 is centred
        // one shift in: it owns samples 3 and 4, not 2 and 3.
        let heard = masked(&chunk, &frames(&[&[], &[0]]), 0, &grid(2, 4));
        assert_eq!(heard, Vec::from([3.0, 4.0]));
    }

    #[test]
    fn a_frame_nobody_speaks_in_masks_to_nothing() {
        let chunk = vec![1.0_f32; 8];
        assert!(masked(&chunk, &frames(&[&[], &[]]), 0, &grid(2, 2)).is_empty());
    }

    #[test]
    fn one_voice_is_as_alike_to_itself_as_a_cosine_gets() {
        let voice = [0.6, 0.8];
        assert!((alike(&voice, 1, &voice, 1) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn averaging_over_members_keeps_a_spread_voice_honest() {
        // Two members pointing 90 degrees apart average to a half-cosine
        // against either of them, not to the tight cosine their sum implies.
        let spread = [1.0, 1.0];
        let one = [1.0, 0.0];
        assert!((alike(&spread, 2, &one, 1) - 0.5).abs() < 1e-6);
    }
}
