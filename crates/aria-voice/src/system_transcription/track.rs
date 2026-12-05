//! The voice track's own thread.
//!
//! The track walks its own fork of the recording on its own clock. Neither
//! thread waits on the other's reads, and neither pins the other's audio.
//! The session hands it each segment's span, and after each chunk it says who
//! spoke the segments it has walked past, while it still holds the track.

use std::ops::Range;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{Scope, ScopedJoinHandle};
use std::time::{Duration, Instant};

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::segmentation::Segmenter;
use aria_kit::speaker::Embedder;

use crate::speaker::{self, Attribution, PyannoteVoices, Revision, VoiceTrack};
use aria_kit::audio::RecordingReader;

/// Maximum audio backlog retained between chunks. Excess audio is skipped
/// to bound memory use and the work remaining after capture ends.
const MAX_LAG_SAMPLES: u64 = canonical_samples(Duration::from_secs(30));

/// Tail-processing budget after capture ends, checked between chunks.
/// One slow inference call can exceed it.
const DRAIN_LIMIT: Duration = Duration::from_secs(3);

/// A voice track running beside the recognizer, inside the session's scope.
pub(super) struct VoiceThread<'scope> {
    track: Arc<Mutex<VoiceTrack>>,
    /// Each segment's span, in the order the session heard them.
    spans: Sender<Option<Range<u64>>>,
    answers: Receiver<Said>,
    walk: Walk,
    thread: Option<ScopedJoinHandle<'scope, ()>>,
}

enum Said {
    Answer(Answer),
    /// The audio ran out, or the drain limit cut the tail.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Walk {
    Running,
    /// It ended as capture did.
    Done,
    /// It ended while capture may still run, so it will answer nothing more.
    Stopped,
}

/// What the track says after a chunk about the segments it was given.
#[derive(Debug, Default)]
pub(super) struct Answer {
    /// What the chunk changed about audio already heard.
    pub(super) revision: Revision,
    /// The first segment `attributions` is for: the first whose answer could
    /// still change. After a revision, the first of the session, since the
    /// track may have changed any answer it gave.
    pub(super) from: usize,
    /// Who spoke each segment from `from` on, as far as the track's answers
    /// reach.
    pub(super) attributions: Vec<Attribution>,
    /// The highest "Speaker N" the track has issued, named or not.
    pub(super) numbers_issued: u32,
    /// Where the track's answers reach: it has heard enough to answer for a
    /// span ending before here, whether asked about one or not.
    pub(super) answers_to: u64,
}

impl<'scope> VoiceThread<'scope> {
    /// Starts the track over `audio`, which must be its own fork of the
    /// recording: the walk releases what it has read.
    pub(super) fn spawn(
        scope: &'scope Scope<'scope, '_>,
        track: VoiceTrack,
        audio: RecordingReader,
    ) -> std::io::Result<Self> {
        let track = Arc::new(Mutex::new(track));
        let walking = Arc::clone(&track);
        let (spans, asked) = channel();
        let (answering, answers) = channel();
        let thread = std::thread::Builder::new()
            .name("aria-transcribe-voices".into())
            .spawn_scoped(scope, move || {
                walk(&walking, audio, &asked, &answering);
                let _ = answering.send(Said::Done);
            })?;
        Ok(Self {
            track,
            spans,
            answers,
            walk: Walk::Running,
            thread: Some(thread),
        })
    }

    pub(super) fn push_span(&self, span: Option<Range<u64>>) {
        // A walk that ended has nothing more to answer, which `answers` reports.
        let _ = self.spans.send(span);
    }

    /// The answers since the last call, and where the walk stands.
    pub(super) fn answers(&mut self) -> (Vec<Answer>, Walk) {
        let answers = drain(&self.answers, &mut self.walk);
        (answers, self.walk)
    }

    /// Waits for the walk to end, and returns the answers it gave since the
    /// last call. `None` when the walk panicked: the track may be half
    /// changed, so nothing more is asked of it.
    ///
    /// Capture must have ended first: the walk's own read is what waits on
    /// it, so joining a thread whose capture is still live waits forever.
    pub(super) fn finish(&mut self) -> Option<Vec<Answer>> {
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::error!("the voice track thread panicked; the tail stays as heard");
            return None;
        }
        Some(self.answers().0)
    }

    /// Once the walk has ended: who spoke the segments from `from` on, as far
    /// as the track got.
    pub(super) fn answer_rest(&self, from: usize, spans: &[Option<Range<u64>>]) -> Answer {
        let voices = lock(&self.track);
        let reached = reached(spans, voices.retained_from());
        Answer {
            revision: Revision::default(),
            from,
            attributions: speaker::attribute_spans(&*voices, &spans[..reached]),
            numbers_issued: voices.numbers_issued(),
            answers_to: voices.answers_to(),
        }
    }
}

/// Takes what the walk said since the last call, and moves `walk` on.
fn drain(said: &Receiver<Said>, walk: &mut Walk) -> Vec<Answer> {
    let mut answers = Vec::new();
    loop {
        match said.try_recv() {
            Ok(Said::Answer(answer)) => answers.push(answer),
            Ok(Said::Done) => *walk = Walk::Done,
            Err(TryRecvError::Empty) => return answers,
            Err(TryRecvError::Disconnected) => {
                if *walk == Walk::Running {
                    *walk = Walk::Stopped;
                }
                return answers;
            }
        }
    }
}

/// How many segments, from the first of `spans`, end before `reach`.
/// Untimed segments count only when a timed one after them does.
fn reached(spans: &[Option<Range<u64>>], reach: u64) -> usize {
    spans
        .iter()
        .rposition(|span| span.as_ref().is_some_and(|span| span.end <= reach))
        .map_or(0, |last| last + 1)
}

/// Hears chunk after chunk until the audio runs out or the drain limit cuts
/// the tail.
fn walk<S: Segmenter, E: Embedder>(
    track: &Mutex<PyannoteVoices<S, E>>,
    mut audio: RecordingReader,
    asked: &Receiver<Option<Range<u64>>>,
    answers: &Sender<Said>,
) {
    let chunk_samples = lock(track).shape().samples as u64;
    // The fork opened where capture stood, so nothing before that is
    // readable; starting at zero would warn its way up to here.
    lock(track).skip_to(audio.held_from());
    let mut spans: Vec<Option<Range<u64>>> = Vec::new();
    // Segments whose answers no chunk still to come can change.
    let mut settled = 0;
    let mut numbers_issued = 0;
    let mut answers_to = 0;
    let mut draining: Option<Instant> = None;
    loop {
        // The lock is never held across `fill_through`: a rewrite must wait on
        // a chunk, never on capture.
        let heard = lock(track).hear(&audio);
        let Some(chunk) = heard else {
            if audio.reached_end() {
                return;
            }
            let want = lock(track).retained_from() + chunk_samples;
            // A capture failure is capture ending abnormally, and its own
            // exit classification names the cause. Here it just means the
            // audio stopped coming.
            if audio.fill_through(want).is_err() {
                return;
            }
            continue;
        };

        let mut voices = lock(track);
        let revision = voices.group(&chunk);
        // Capture's total, not this window's edge: audio still queued for the
        // fork is backlog too.
        let written = audio.written();
        let behind = written.saturating_sub(voices.retained_from());
        if behind > MAX_LAG_SAMPLES {
            tracing::warn!(
                behind_seconds = canonical_duration(behind).as_secs(),
                skipped_seconds = canonical_duration(behind - MAX_LAG_SAMPLES).as_secs(),
                "the voice track cannot keep up; this stretch will have no speaker"
            );
            voices.skip_to(written - MAX_LAG_SAMPLES);
        }
        tracing::debug!(
            at_seconds = canonical_duration(chunk.at).as_secs(),
            behind_seconds = canonical_duration(behind).as_secs(),
            "voice track heard a chunk"
        );
        // Answered here, with the chunk grouped and the track still held, so
        // no answer reads a chunk half heard.
        spans.extend(asked.try_iter());
        let from = if revision.revised() { 0 } else { settled };
        let reach = voices.answers_to();
        let reached_to = from + reached(&spans[from..], reach);
        let issued = voices.numbers_issued();
        // Sent as the reach moves, too: through silence, how far the track
        // has heard is what ends a segment's wait for its voice.
        if revision.revised() || reached_to > from || issued != numbers_issued || reach > answers_to
        {
            let attributions = speaker::attribute_spans(&*voices, &spans[from..reached_to]);
            settled = from + reached(&spans[from..reached_to], voices.retained_from());
            numbers_issued = issued;
            answers_to = reach;
            // A closed channel means the recognizer is gone, and the walk
            // is about to run out of audio anyway.
            let _ = answers.send(Said::Answer(Answer {
                revision,
                from,
                attributions,
                numbers_issued,
                answers_to,
            }));
        }
        let retained = voices.retained_from();
        drop(voices);
        audio.release_before(retained);

        // The recording's end, not this reader's: `reached_end()` only turns true
        // on a read past the audio the reader holds, which a reader with a
        // backlog does not make — so it would start the clock after the wait
        // it is meant to bound.
        if audio.ended_at().is_some()
            && draining.get_or_insert_with(Instant::now).elapsed() > DRAIN_LIMIT
        {
            tracing::warn!(
                behind_seconds = canonical_duration(behind).as_secs(),
                "the voice track ran out of time; the tail stays unnamed"
            );
            return;
        }
    }
}

fn lock<T>(held: &Mutex<T>) -> MutexGuard<'_, T> {
    held.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use aria_kit::segmentation::{Activity, ChunkShape, SegmentationError};
    use aria_kit::speaker::SpeakerError;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::speaker::Grouping;
    use crate::speaker::testing::{OWN, Voice};
    use aria_kit::audio::{Recording, RecordingWriter};

    use super::*;

    #[test]
    fn a_walk_that_ends_without_saying_it_is_done_stopped() {
        let (said, heard) = channel();
        let mut walk = Walk::Running;
        said.send(Said::Answer(Answer::default())).unwrap();
        drain(&heard, &mut walk);
        assert_eq!(walk, Walk::Running);

        said.send(Said::Done).unwrap();
        drop(said);
        drain(&heard, &mut walk);
        assert_eq!(walk, Walk::Done, "the audio ran out");
        drain(&heard, &mut walk);
        assert_eq!(walk, Walk::Done, "a done walk stays done once asked again");

        let (said, heard) = channel::<Said>();
        let mut walk = Walk::Running;
        drop(said);
        drain(&heard, &mut walk);
        assert_eq!(walk, Walk::Stopped, "it panicked mid-session");
    }

    #[test]
    fn only_segments_inside_the_reach_are_answered_for() {
        let spans = [Some(0..10), None, Some(10..20), Some(15..30), None];
        assert_eq!(reached(&spans, 20), 3);
        assert_eq!(reached(&spans, 5), 0);
    }

    /// Nobody reads the primary recording; the track still walks.
    #[test]
    fn the_track_walks_while_nobody_reads_the_recording() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        let chunks = 4;
        let voices = Arc::new(Mutex::new(one_voice()));
        let walking = Arc::clone(&voices);
        let (_asking, asked) = channel();
        let (sender, _answers) = channel();

        let walker = std::thread::spawn(move || walk(&walking, audio, &asked, &sender));
        capture.push(&vec![0.1; HOP_SAMPLES * chunks]);
        capture.finish();
        walker.join().expect("the walk finishes");

        assert_eq!(
            lock(&voices).retained_from(),
            (HOP_SAMPLES * chunks) as u64,
            "the track should reach the end of a recording nobody else read"
        );
    }

    #[test]
    fn a_track_that_falls_behind_gives_up_on_the_audio_it_skipped() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        let over_cap = MAX_LAG_SAMPLES as usize * 2;
        let hops = over_cap / HOP_SAMPLES;
        capture.push(&vec![0.1; over_cap]);
        capture.finish();
        let voices = Arc::new(Mutex::new(one_voice()));
        let (_asking, asked) = channel();
        let (sender, _answers) = channel();

        walk(&voices, audio, &asked, &sender);

        let heard = lock(&voices).heard_so_far();
        let voiceprints = heard.first().map_or(0, |voice| voice.voiceprints);
        assert!(
            voiceprints < hops,
            "a track past the cap should skip the backlog, not hear all {hops} hops of it"
        );
        assert!(
            voiceprints >= hops / 4,
            "and should still hear the audio inside the cap, not give up on the lot"
        );
    }

    /// A net too slow to walk a backlog inside the drain limit, so the tail
    /// has to give up rather than hold the stop.
    struct Crawling;

    impl Segmenter for Crawling {
        fn shape(&self) -> ChunkShape {
            ChunkShape {
                samples: HOP_SAMPLES,
                frame_shift: 320,
                frame_size: 320,
                speakers: 3,
            }
        }

        fn segment(&mut self, _chunk: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            std::thread::sleep(Duration::from_millis(1_000));
            Ok(Vec::new())
        }
    }

    /// Counts its chunks. On the first, it pushes `late` samples into capture,
    /// so they queue behind the window the walk is busy with.
    struct Interrupting {
        calls: Arc<AtomicUsize>,
        capture: Option<RecordingWriter>,
        late: usize,
    }

    impl Segmenter for Interrupting {
        fn shape(&self) -> ChunkShape {
            Crawling.shape()
        }

        fn segment(&mut self, _chunk: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(mut capture) = self.capture.take() {
                capture.push(&vec![0.1; self.late]);
                capture.finish();
            }
            Ok(Vec::new())
        }
    }

    /// Hears one voice speaking through every chunk.
    struct Speaking;

    impl Segmenter for Speaking {
        fn shape(&self) -> ChunkShape {
            Crawling.shape()
        }

        fn segment(&mut self, _chunk: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            let shape = self.shape();
            Ok(vec![
                Activity::SILENT.speaking(0);
                shape.samples / shape.frame_shift
            ])
        }
    }

    /// Hears one voice through chunks as wide as the shipped net's, five hops.
    struct SpeakingWide;

    impl Segmenter for SpeakingWide {
        fn shape(&self) -> ChunkShape {
            ChunkShape {
                samples: HOP_SAMPLES * 5,
                ..Crawling.shape()
            }
        }

        fn segment(&mut self, _chunk: &[f32]) -> Result<Vec<Activity>, SegmentationError> {
            let shape = self.shape();
            Ok(vec![
                Activity::SILENT.speaking(0);
                shape.samples / shape.frame_shift
            ])
        }
    }

    #[test]
    fn a_segment_is_answered_again_until_no_chunk_to_come_can_change_it() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        let voices = Arc::new(Mutex::new(PyannoteVoices::new(
            SpeakingWide,
            Voice(OWN),
            Vec::new(),
            Grouping::default(),
        )));
        let (asking, asked) = channel();
        let (sender, answers) = channel();
        // Late enough that the voice is named before the segment is reached,
        // and all of it within the backlog the walk keeps.
        let at = (HOP_SAMPLES * 10) as u64;
        asking.send(Some(at..at + HOP_SAMPLES as u64)).unwrap();
        capture.push(&vec![0.1; HOP_SAMPLES * 15]);
        capture.finish();

        walk(&voices, audio, &asked, &sender);
        drop(sender);

        let asked_about: Vec<Attribution> = answers
            .iter()
            .filter_map(|said| match said {
                Said::Answer(answer) if answer.from == 0 => answer.attributions.first().cloned(),
                Said::Answer(_) | Said::Done => None,
            })
            .collect();
        assert!(
            asked_about.len() > 1,
            "answered once a chunk reached past it, then until its frames were final"
        );
        assert!(
            asked_about
                .iter()
                .all(|answer| matches!(answer, Attribution::Named(_))),
            "{asked_about:?}"
        );
    }

    #[test]
    fn the_track_says_how_far_it_reaches_with_nothing_asked() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        let voices = Arc::new(Mutex::new(one_voice()));
        let (_asking, asked) = channel();
        let (sender, answers) = channel();
        capture.push(&vec![0.1; HOP_SAMPLES * 8]);
        capture.finish();

        walk(&voices, audio, &asked, &sender);
        drop(sender);

        let reaches: Vec<u64> = answers
            .iter()
            .filter_map(|said| match said {
                Said::Answer(answer) => Some(answer.answers_to),
                Said::Done => None,
            })
            .collect();
        assert!(reaches.len() > 1, "{reaches:?}");
        assert!(
            reaches.windows(2).all(|pair| pair[0] < pair[1]),
            "one answer each time the reach moves: {reaches:?}"
        );
    }

    fn one_voice() -> PyannoteVoices<Speaking, Voice> {
        PyannoteVoices::new(Speaking, Voice(OWN), Vec::new(), Grouping::default())
    }

    /// Hears nobody, so the walk's cost is the segmenter's alone.
    struct Deaf;

    impl Embedder for Deaf {
        fn embed(&mut self, _window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
            Ok(None)
        }

        fn dimension(&self) -> usize {
            2
        }
    }

    #[test]
    fn a_tail_too_slow_to_walk_gives_up_rather_than_holding_the_stop() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        // Pushed while capture is live, so the walk takes the lot into its
        // window in one read and then grinds without reading again. Capture
        // ends after that, which the walk can only learn from the recording —
        // its own `reached_end()` went stale at the read before.
        capture.push(&vec![0.1; HOP_SAMPLES * 400]);
        let writing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            capture.finish();
        });
        let voices = Arc::new(Mutex::new(PyannoteVoices::new(
            Crawling,
            Deaf,
            Vec::new(),
            Grouping::default(),
        )));
        let (_asking, asked) = channel();
        let (sender, _answers) = channel();

        let started = Instant::now();
        walk(&voices, audio, &asked, &sender);

        writing.join().expect("capture finishes");
        // The cap leaves 30 s of backlog; at a second a chunk that is fifteen
        // seconds of walking, and the limit is the only thing that cuts it.
        assert!(
            started.elapsed() < DRAIN_LIMIT * 2,
            "the tail should give up near the drain limit, not walk the whole cap"
        );
    }

    #[test]
    fn audio_queued_behind_the_window_counts_as_backlog() {
        let (recording, mut capture) = Recording::open();
        let audio = recording.fork();
        // The walk takes this whole cap into its window in one read.
        capture.push(&vec![0.1; MAX_LAG_SAMPLES as usize]);
        let calls = Arc::new(AtomicUsize::new(0));
        let voices = Arc::new(Mutex::new(PyannoteVoices::new(
            Interrupting {
                calls: Arc::clone(&calls),
                capture: Some(capture),
                late: MAX_LAG_SAMPLES as usize * 2,
            },
            Deaf,
            Vec::new(),
            Grouping::default(),
        )));
        let (_asking, asked) = channel();
        let (sender, _answers) = channel();

        walk(&voices, audio, &asked, &sender);

        let window_chunks = MAX_LAG_SAMPLES as usize / HOP_SAMPLES;
        assert!(
            calls.load(Ordering::SeqCst) < window_chunks + window_chunks / 3,
            "the late audio should skip the window the walk was in, not wait behind it"
        );
    }

    const HOP_SAMPLES: usize = 32_000;
}
