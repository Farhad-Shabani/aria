//! Transcribes a whole saved recording. Aria decodes each window with all of
//! its audio there. It tells voices apart over the whole recording, on each
//! side separately.

use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;

use aria_kit::audio::{
    Recording, RecordingReader, RecordingWriter, canonical_duration, canonical_samples,
    f32_from_pcm16, pcm16_from_f32,
};
use aria_kit::speaker::settle;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_kit::transcription::{SentenceBoundary, ends_sentence};
use aria_kit::voice_activity::{SPEECH_THRESHOLD, SileroVad, VoiceActivityDetector};
use aria_primitives::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_stt::EngineConfig;

use super::super::lines::HeardLine;
use super::super::paragraphs::{Paragraphs, Segment};
use super::super::repeats::{Said, repeats};
use super::super::session::{mark, silence};
use super::super::side::Side;
use super::super::tap::{Gap, GapKind, NOTICED_GAP};
use super::super::{SpeakerModel, SystemTranscriptionError};
use super::SessionError;
use super::audio::AudioFile;
use super::document::Place;
use super::finish::Decoder;
use crate::speaker::{self, Chunk, Grouping, Label, Profile, VoiceTrack, attribute_spans};
use crate::stt::{Language, Recognizer, TranscriptionError};

/// The longest audio decoded at once. Parakeet leaves out phrases of longer
/// recordings, and every engine takes this much live.
const MAX_WINDOW: usize = canonical_samples(Duration::from_secs(20)) as usize;
/// A window ends in the middle of the quietest run of this many steps.
const QUIET_STEPS: usize = 10;
const STEP: usize = canonical_samples(Duration::from_millis(20)) as usize;

/// A pause this long between words can change the speaker.
const TURN_PAUSE: u64 = canonical_samples(Duration::from_secs(1));
const MAX_SEGMENT_WORDS: usize = 40;
/// Fewer words than this by another voice inside someone's sentence are a
/// mistake at its edge, not a turn.
const LEAST_TURN_WORDS: usize = 3;
/// Up to this many words beside a repeat, in its voice, are the rest of it.
const MOST_REST_WORDS: usize = 3;

/// Transcribes everything `audio` has. `proceed` runs after each window. It can
/// block to hold the work there, or return `false` to end it. A side that can't
/// be transcribed doesn't cost the other: see [`Heard::failed`].
pub(super) fn transcribe(
    audio: &AudioFile,
    decoder: &Decoder,
    language: &Language,
    cancel: &CancelToken,
    mut proceed: impl FnMut() -> bool,
) -> Result<Heard, SessionError> {
    let engine = EngineConfig::try_from(decoder.config.engine.config().clone())
        .and_then(|engine| engine.load(cancel))
        .map_err(decode_failed)?;
    let mut words = Words::from_engine(engine, language, cancel)?;
    let mut transcribe = |side| {
        // An engine that panics on one side leaves the other.
        panic::catch_unwind(AssertUnwindSafe(|| {
            transcribe_side(audio, side, &mut words, decoder, cancel, &mut proceed)
        }))
        .unwrap_or(Err(SessionError::Panicked))
    };
    let theirs = transcribe(Side::Theirs);
    if cancel.is_cancelled() || matches!(theirs, Err(SessionError::CalledOff)) {
        return Err(SessionError::CalledOff);
    }
    let yours = match audio.saved_to(Side::Yours)? {
        0 => Ok(HeardSide::default()),
        _ => transcribe(Side::Yours),
    };
    if cancel.is_cancelled() || matches!(yours, Err(SessionError::CalledOff)) {
        return Err(SessionError::CalledOff);
    }
    Heard::of_sides(theirs, yours, Arc::clone(&decoder.vocabulary))
}

/// `proceed` runs after each window.
fn transcribe_side(
    audio: &AudioFile,
    side: Side,
    words: &mut Words<'_>,
    decoder: &Decoder,
    cancel: &CancelToken,
    mut proceed: impl FnMut() -> bool,
) -> Result<HeardSide, SessionError> {
    words.start_over();
    let mut voices = Voices::load(decoder, side)?;
    let mut failed = None;
    audio.replay(side, |samples| {
        let samples: Vec<f32> = samples.iter().copied().map(f32_from_pcm16).collect();
        let taken = voices
            .as_mut()
            .map_or(Ok(()), |voices| voices.hear(&samples))
            .and_then(|()| words.hear(&samples));
        match taken {
            Ok(false) => true,
            Ok(true) if proceed() && !cancel.is_cancelled() => true,
            Ok(true) => {
                failed = Some(TranscriptionError::Cancelled);
                false
            }
            Err(error) => {
                failed = Some(error);
                false
            }
        }
    })?;
    if let Some(error) = failed {
        return Err(decode_failed(error));
    }
    let words = words.finish().map_err(decode_failed)?;
    let speakers = match voices {
        Some(voices) => voices.finish(&words, cancel).map_err(decode_failed)?,
        None => vec![None; words.len()],
    };
    let mut gaps = audio.gaps(side)?;
    gaps.retain(|gap| gap.lasted >= NOTICED_GAP);
    Ok(HeardSide {
        words,
        speakers,
        gaps,
    })
}

#[derive(Default)]
pub(super) struct HeardSide {
    words: Vec<Word>,
    speakers: Vec<Option<Label>>,
    gaps: Vec<Gap>,
}

pub(super) struct Heard {
    theirs: HeardSide,
    yours: HeardSide,
    /// Which of your words only repeat theirs.
    repeats: Vec<bool>,
    failed: Option<Side>,
    vocabulary: Arc<VocabularyMatcher>,
}

struct Sentence<'a> {
    side: Side,
    span: Range<u64>,
    /// The middle of its first word.
    at: u64,
    text: String,
    speaker: Option<&'a Label>,
}

impl Heard {
    /// Fails when one side failed and the other has no words.
    fn of_sides(
        theirs: Result<HeardSide, SessionError>,
        yours: Result<HeardSide, SessionError>,
        vocabulary: Arc<VocabularyMatcher>,
    ) -> Result<Self, SessionError> {
        let (side, error, heard) = match (theirs, yours) {
            (Ok(theirs), Ok(yours)) => return Ok(Self::new(theirs, yours, vocabulary)),
            (Err(error), Ok(yours)) => (Side::Theirs, error, yours),
            (Ok(theirs), Err(error)) => (Side::Yours, error, theirs),
            (Err(error), Err(_)) => return Err(error),
        };
        if heard.words.is_empty() {
            return Err(error);
        }
        tracing::warn!(?side, error = %error_chain(&error), "one side of a session could not be transcribed");
        let (theirs, yours) = match side {
            Side::Theirs => (HeardSide::default(), heard),
            Side::Yours => (heard, HeardSide::default()),
        };
        Ok(Self {
            failed: Some(side),
            ..Self::new(theirs, yours, vocabulary)
        })
    }

    fn new(theirs: HeardSide, mut yours: HeardSide, vocabulary: Arc<VocabularyMatcher>) -> Self {
        fn said(side: &HeardSide) -> Vec<Said<'_>> {
            side.words
                .iter()
                .map(|word| Said {
                    text: &word.text,
                    span: word.span.clone(),
                    is_timed: word.is_timed,
                })
                .collect()
        }
        let mut repeats = repeats(&said(&yours), &said(&theirs));
        hide_rests(&yours, &mut repeats);
        // Nobody else says who is at the microphone, so an unknown voice there
        // counts as the first one.
        for speaker in &mut yours.speakers {
            speaker.get_or_insert(Label::Anonymous(1));
        }
        Self {
            repeats,
            theirs,
            yours,
            failed: None,
            vocabulary,
        }
    }

    fn side(&self, side: Side) -> &HeardSide {
        match side {
            Side::Theirs => &self.theirs,
            Side::Yours => &self.yours,
        }
    }

    fn is_repeat(&self, side: Side, word: usize) -> bool {
        side == Side::Yours && self.repeats[word]
    }

    pub(super) fn is_empty(&self) -> bool {
        !Side::BOTH.into_iter().any(|side| self.has_words(side))
    }

    pub(super) fn has_words(&self, side: Side) -> bool {
        !self.side(side).words.is_empty()
    }

    /// The side that couldn't be transcribed, and has no words here.
    pub(super) fn failed(&self) -> Option<Side> {
        self.failed
    }

    /// The lines of both sides in order of time. Leaves out the words that fall
    /// in `taken` on their side, and the marks of the lines there. `taken` must
    /// be in order of its starts. No line goes on across the start of a taken
    /// place. Your words that only repeat theirs are in
    /// [`Self::repeated_lines`] instead.
    pub(super) fn lines(&self, taken: &[Place]) -> Vec<HeardLine> {
        self.lines_of(taken, false)
    }

    /// The same for your words that only repeat theirs.
    pub(super) fn repeated_lines(&self, taken: &[Place]) -> Vec<HeardLine> {
        self.lines_of(taken, true)
    }

    fn lines_of(&self, taken: &[Place], repeated: bool) -> Vec<HeardLine> {
        let mut said: Vec<Sentence<'_>> = Vec::new();
        let [(their_gaps, their_timed), (your_gaps, your_timed)] = Side::BOTH.map(|side| {
            let places = TakenPlaces::on(side, taken);
            let gaps = match repeated {
                false => self.gaps_outside(side, &places),
                true => Vec::new(),
            };
            let is_timed = self.say(side, &places, &gaps, repeated, &mut said);
            (gaps, is_timed)
        });
        // Stable, so what they said comes ahead of what you said to it.
        said.sort_by_key(|sentence| sentence.span.start);
        let mut starts: Vec<u64> = taken
            .iter()
            .map(|place| canonical_samples(place.span.start))
            .collect();
        starts.sort_unstable();

        let mut paragraphs = Paragraphs::default();
        let mut passed = 0;
        let mut their_gaps = their_gaps.into_iter().peekable();
        let mut your_gaps = your_gaps.into_iter().peekable();
        for sentence in said {
            let now_passed = starts.partition_point(|&start| start <= sentence.at);
            if std::mem::replace(&mut passed, now_passed) != now_passed {
                paragraphs.close();
            }
            // A pause stops both sides, so its mark isn't part of what you said
            // after it.
            while sentence.side == Side::Yours
                && let Some(gap) = their_gaps
                    .next_if(|gap| gap.kind == GapKind::Paused && gap.at <= sentence.span.start)
            {
                paragraphs.add(&segment(Side::Theirs, mark(gap), silence(gap)), None);
            }
            let gaps = match sentence.side {
                Side::Theirs => &mut their_gaps,
                Side::Yours => &mut your_gaps,
            };
            let mut marked = String::new();
            while let Some(gap) = gaps.next_if(|gap| gap.at <= sentence.span.start) {
                marked.push_str(&mark(gap));
                marked.push(' ');
            }
            let text = &sentence.text;
            let (correction, closing) = self.vocabulary.correct_segment(text);
            marked.push_str(correction.as_deref().unwrap_or(text));
            let segment = Segment {
                closing,
                ..segment(sentence.side, marked, sentence.span)
            };
            paragraphs.add(&segment, sentence.speaker);
        }
        for gap in their_gaps {
            paragraphs.add(&segment(Side::Theirs, mark(gap), silence(gap)), None);
        }
        let last = self.yours.speakers.last().and_then(Option::as_ref);
        for gap in your_gaps {
            paragraphs.add(&segment(Side::Yours, mark(gap), silence(gap)), last);
        }
        paragraphs.close();
        let mut lines: Vec<_> = paragraphs
            .closed()
            .iter()
            .map(|paragraph| HeardLine {
                is_timed: match paragraph.side {
                    Side::Theirs => their_timed,
                    Side::Yours => your_timed,
                },
                ..HeardLine::from(paragraph)
            })
            .collect();
        lines.sort_by_key(|line| line.from);
        lines
    }

    /// Adds what `side` says outside `taken`, split at `gaps`. Returns whether
    /// the engine timed all of it.
    fn say<'a>(
        &'a self,
        side: Side,
        taken: &TakenPlaces,
        gaps: &[Gap],
        repeated: bool,
        all: &mut Vec<Sentence<'a>>,
    ) -> bool {
        let heard = self.side(side);
        let mut parts = vec![Vec::new(); taken.spans.len() + 1];
        for (index, (word, speaker)) in heard.words.iter().zip(&heard.speakers).enumerate() {
            if self.is_repeat(side, index) == repeated
                && let Some(part) = taken.part_of(word)
            {
                parts[part].push((word, speaker.as_ref()));
            }
        }
        for part in &parts {
            all.extend(sentences(part, gaps).map(|said| {
                let (first, speaker) = said[0];
                Sentence {
                    side,
                    span: first.span.start..said[said.len() - 1].0.span.end,
                    at: first.middle(),
                    text: said
                        .iter()
                        .map(|(word, _)| word.text.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                    speaker,
                }
            }));
        }
        parts.iter().flatten().all(|(word, _)| word.is_timed)
    }

    /// The gaps of `side` that no line in `taken` marks. A mark is in the line
    /// of the next word, or in a line of its own.
    fn gaps_outside(&self, side: Side, taken: &TakenPlaces) -> Vec<Gap> {
        let heard = self.side(side);
        // A side without words keeps its lines from before, with their marks.
        if heard.words.is_empty() {
            return Vec::new();
        }
        heard
            .gaps
            .iter()
            .filter(|gap| {
                let next = heard.words.partition_point(|word| word.span.start < gap.at);
                !taken.starts_at(gap.at)
                    && heard
                        .words
                        .get(next)
                        .is_none_or(|word| taken.part_of(word).is_some())
            })
            .copied()
            .collect()
    }

    /// Who said each word of `side`, and when. Leaves out words that only
    /// repeat the other side.
    pub(super) fn said(
        &self,
        side: Side,
    ) -> impl Iterator<Item = (Range<Duration>, Option<&Label>)> {
        let heard = self.side(side);
        heard
            .words
            .iter()
            .zip(&heard.speakers)
            .enumerate()
            .filter(move |&(index, _)| !self.is_repeat(side, index))
            .map(|(_, (word, speaker))| {
                let span = canonical_duration(word.span.start)..canonical_duration(word.span.end);
                (span, speaker.as_ref())
            })
    }

    pub(super) fn voices(&self, side: Side) -> impl Iterator<Item = &Label> {
        self.side(side).speakers.iter().flatten()
    }
}

struct TakenPlaces {
    spans: Vec<Range<u64>>,
    /// The latest end of the places up to each one, so one look says whether a
    /// word is in any of them.
    ends: Vec<u64>,
    /// In milliseconds, because a saved line has no finer start.
    starts: Vec<u128>,
}

impl TakenPlaces {
    fn on(side: Side, taken: &[Place]) -> Self {
        let on_side = || taken.iter().filter(|place| place.side == side);
        let spans: Vec<_> = on_side()
            .map(|place| canonical_samples(place.span.start)..canonical_samples(place.span.end))
            .collect();
        Self {
            ends: spans
                .iter()
                .scan(0, |end, span| {
                    *end = span.end.max(*end);
                    Some(*end)
                })
                .collect(),
            starts: on_side()
                .map(|place| place.span.start.as_millis())
                .collect(),
            spans,
        }
    }

    /// Which part between the places has `word`. `None` when a place has it.
    fn part_of(&self, word: &Word) -> Option<usize> {
        let middle = word.middle();
        let part = self.spans.partition_point(|span| span.start <= middle);
        (part == 0 || self.ends[part - 1] <= middle).then_some(part)
    }

    fn starts_at(&self, at: u64) -> bool {
        self.starts.contains(&canonical_duration(at).as_millis())
    }
}

fn decode_failed(error: TranscriptionError) -> SessionError {
    match error {
        TranscriptionError::Cancelled => SessionError::CalledOff,
        error => SessionError::Decode(SystemTranscriptionError::Transcription(error)),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Word {
    text: String,
    span: Range<u64>,
    /// The engine timed it, so `span` is not estimated.
    is_timed: bool,
}

impl Word {
    fn middle(&self) -> u64 {
        self.span.start + (self.span.end - self.span.start) / 2
    }
}

struct Words<'a> {
    engine: Box<dyn Recognizer>,
    language: &'a Language,
    cancel: &'a CancelToken,
    vad: Option<SileroVad>,
    held: Vec<f32>,
    held_from: u64,
    found: Vec<Word>,
}

impl<'a> Words<'a> {
    fn from_engine(
        engine: Box<dyn Recognizer>,
        language: &'a Language,
        cancel: &'a CancelToken,
    ) -> Result<Self, SessionError> {
        engine
            .validate_language(language, cancel)
            .map_err(decode_failed)?;
        Ok(Self {
            engine,
            language,
            cancel,
            vad: speaker::speech_gate(),
            held: Vec::with_capacity(2 * MAX_WINDOW),
            held_from: 0,
            found: Vec::new(),
        })
    }
    fn start_over(&mut self) {
        self.held.clear();
        self.held_from = 0;
        self.found.clear();
    }

    /// Returns whether it decoded a window.
    fn hear(&mut self, samples: &[f32]) -> Result<bool, TranscriptionError> {
        self.held.extend_from_slice(samples);
        let mut decoded = false;
        while self.held.len() >= MAX_WINDOW {
            self.decode(quietest_point(&self.held[..MAX_WINDOW]))?;
            decoded = true;
        }
        Ok(decoded)
    }

    fn finish(&mut self) -> Result<Vec<Word>, TranscriptionError> {
        self.decode(self.held.len())?;
        Ok(std::mem::take(&mut self.found))
    }

    fn decode(&mut self, samples: usize) -> Result<(), TranscriptionError> {
        let window = &self.held[..samples];
        let span = self.held_from..self.held_from + samples as u64;
        // Some recognizers make words up where nobody speaks.
        if self.vad.as_mut().is_none_or(|vad| has_speech(vad, window)) {
            let heard = match self
                .engine
                .recognize_with(window, self.language, self.cancel)
            {
                Err(TranscriptionError::NoSpeech) => None,
                heard => Some(heard?),
            };
            if let Some(heard) = heard {
                let texts: Vec<&str> = heard.as_str().split_whitespace().collect();
                let is_timed = !heard.words().is_empty();
                let places = if is_timed {
                    heard
                        .words()
                        .iter()
                        .map(|word| word.span_in(span.clone()))
                        .collect::<Result<Vec<_>, _>>()?
                } else {
                    let speech = speech_in(self.vad.as_mut(), window);
                    spread(&speech, texts.len())
                        .map(|place| span.start + place.start..span.start + place.end)
                        .collect()
                };
                for (text, span) in texts.into_iter().zip(places) {
                    self.found.push(Word {
                        text: text.to_owned(),
                        span,
                        is_timed,
                    });
                }
            }
        }
        self.held.drain(..samples);
        self.held_from = span.end;
        Ok(())
    }
}

/// Where to end `window`: the quietest place in its second half.
fn quietest_point(window: &[f32]) -> usize {
    let earliest = window.len() / 2;
    let energies: Vec<f32> = window[earliest..]
        .chunks_exact(STEP)
        .map(|step| step.iter().map(|sample| sample * sample).sum())
        .collect();
    let quietest = energies
        .windows(QUIET_STEPS)
        .map(|steps| steps.iter().sum::<f32>())
        .enumerate()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .map_or(0, |(index, _)| index);
    earliest + (quietest + QUIET_STEPS / 2) * STEP
}

fn has_speech(vad: &mut SileroVad, window: &[f32]) -> bool {
    vad.reset();
    window.chunks_exact(SileroVad::FRAME_SAMPLES).any(|frame| {
        let frame: Vec<i16> = frame.iter().copied().map(pcm16_from_f32).collect();
        // When the check fails, the recognizer decides.
        vad.probability(&frame)
            .map_or(true, |probability| probability >= SPEECH_THRESHOLD)
    })
}

/// The parts of `window` where somebody speaks, or all of it when none is
/// found.
fn speech_in(vad: Option<&mut SileroVad>, window: &[f32]) -> Vec<Range<u64>> {
    let mut speech: Vec<Range<u64>> = Vec::new();
    if let Some(vad) = vad {
        vad.reset();
        let frames = window.chunks_exact(SileroVad::FRAME_SAMPLES);
        for (frame, at) in frames.zip((0_u64..).step_by(SileroVad::FRAME_SAMPLES)) {
            let frame: Vec<i16> = frame.iter().copied().map(pcm16_from_f32).collect();
            let speaks = vad
                .probability(&frame)
                .is_ok_and(|probability| probability >= SPEECH_THRESHOLD);
            let end = at + SileroVad::FRAME_SAMPLES as u64;
            match speech.last_mut() {
                _ if !speaks => {}
                Some(last) if last.end == at => last.end = end,
                _ => speech.push(at..end),
            }
        }
    }
    if speech.is_empty() {
        speech.push(0..window.len() as u64);
    }
    speech
}

/// Places `count` words evenly along `speech`, never in a silence between.
fn spread(speech: &[Range<u64>], count: usize) -> impl Iterator<Item = Range<u64>> {
    let spoken: u64 = speech.iter().map(|part| part.end - part.start).sum();
    let place = move |mut along: u64, is_end: bool| {
        for part in speech {
            let length = part.end - part.start;
            if along < length || (is_end && along == length) {
                return part.start + along;
            }
            along -= length;
        }
        speech.last().map_or(0, |part| part.end)
    };
    let count = count as u64;
    (0..count).map(move |index| {
        let start = place(index * spoken / count, false);
        start..place((index + 1) * spoken / count, true).max(start)
    })
}

struct Voices {
    track: VoiceTrack,
    writer: RecordingWriter,
    reader: RecordingReader,
    chunks: Vec<Chunk>,
}

impl Voices {
    fn load(decoder: &Decoder, side: Side) -> Result<Option<Self>, SessionError> {
        if decoder.speaker_model == SpeakerModel::Missing {
            return Ok(None);
        }
        let enrolled: Vec<Profile> = match side {
            Side::Theirs => speaker::enrolled(&decoder.speaker),
            Side::Yours => speaker::enrolled_at_microphone(&decoder.speaker),
        };
        let track = speaker::embedder(&decoder.speaker).and_then(|embedder| {
            speaker::voice_track(
                &decoder.speaker.segmentation_model,
                embedder,
                enrolled,
                Grouping::default(),
            )
        });
        let (reader, writer) = Recording::open();
        track
            .map(|track| Self {
                track,
                writer,
                reader,
                chunks: Vec::new(),
            })
            // The live transcript has speakers, so one without them is worse.
            .ok_or(SessionError::SpeakerModel)
            .map(Some)
    }

    fn hear(&mut self, samples: &[f32]) -> Result<(), TranscriptionError> {
        self.writer.push(samples);
        self.reader
            .fill_available()
            .map_err(TranscriptionError::Capture)?;
        while let Some(chunk) = self.track.hear(&self.reader) {
            self.chunks.push(chunk);
        }
        self.reader.release_before(self.track.retained_from());
        Ok(())
    }

    fn finish(
        mut self,
        words: &[Word],
        cancel: &CancelToken,
    ) -> Result<Vec<Option<Label>>, TranscriptionError> {
        self.writer.finish();
        self.reader.fill().map_err(TranscriptionError::Capture)?;
        while let Some(chunk) = self.track.hear(&self.reader) {
            self.chunks.push(chunk);
        }
        if !self.track.group_whole(&self.chunks, cancel) {
            return Err(TranscriptionError::Cancelled);
        }
        let spans: Vec<_> = words.iter().map(|word| Some(word.span.clone())).collect();
        let mut speakers: Vec<_> = attribute_spans(&self.track, &spans)
            .into_iter()
            .map(speaker::Attribution::into_label)
            .collect();
        steady(words, &mut speakers);
        Ok(speakers)
    }
}

/// Gives each word nobody holds a neighbor's speaker, and takes back a change
/// of speaker for a word or two inside a sentence.
fn steady(words: &[Word], speakers: &mut [Option<Label>]) {
    settle(speakers, |index| {
        index == 0 || pause_before(words, index) >= TURN_PAUSE
    });
    let mut from = 0;
    while from < speakers.len() {
        let to = (from..speakers.len())
            .find(|&index| speakers[index] != speakers[from])
            .unwrap_or(speakers.len());
        let cuts_in = from > 0
            && !ends_sentence(&words[from - 1].text)
            && pause_before(words, from) < TURN_PAUSE;
        if cuts_in && to - from < LEAST_TURN_WORDS {
            let speaker = speakers[from - 1].clone();
            speakers[from..to].fill(speaker);
        }
        from = to;
    }
}

/// Marks a few words right beside a repeat, in the same voice, as part of it.
/// The microphone garbles some of what it hears from the loudspeakers.
fn hide_rests(yours: &HeardSide, repeats: &mut [bool]) {
    let HeardSide {
        words, speakers, ..
    } = yours;
    let mut from = 0;
    while from < words.len() {
        if repeats[from] {
            from += 1;
            continue;
        }
        let is_near = |index| pause_before(words, index) < TURN_PAUSE;
        let is_same = |index: usize| speakers[index] == speakers[from];
        let to = (from + 1..words.len())
            .find(|&index| repeats[index] || !is_same(index) || !is_near(index))
            .unwrap_or(words.len());
        let follows = from > 0 && repeats[from - 1] && is_same(from - 1) && is_near(from);
        let is_followed = to < words.len() && repeats[to] && is_same(to) && is_near(to);
        // Words without a speaker can be from different people.
        if speakers[from].is_some() && to - from <= MOST_REST_WORDS && (follows || is_followed) {
            repeats[from..to].fill(true);
        }
        from = to;
    }
}

fn pause_before(words: &[Word], index: usize) -> u64 {
    words[index]
        .span
        .start
        .saturating_sub(words[index - 1].span.end)
}

fn sentences<'a, 'w>(
    mut words: &'a [(&'w Word, Option<&'w Label>)],
    gaps: &'a [Gap],
) -> impl Iterator<Item = &'a [(&'w Word, Option<&'w Label>)]> {
    std::iter::from_fn(move || {
        let to = (1..words.len())
            .find(|&index| {
                let (before, speaker) = words[index - 1];
                let (word, next_speaker) = words[index];
                next_speaker != speaker
                    || ends_sentence(&before.text)
                    || word.span.start.saturating_sub(before.span.end) >= TURN_PAUSE
                    || index >= MAX_SEGMENT_WORDS
                    || gaps
                        .iter()
                        .any(|gap| before.span.start < gap.at && gap.at <= word.span.start)
            })
            .unwrap_or(words.len());
        let (said, rest) = words.split_at(to);
        words = rest;
        (!said.is_empty()).then_some(said)
    })
}

fn segment(side: Side, text: String, span: Range<u64>) -> Segment {
    Segment {
        side,
        label: None,
        text,
        from: span.start,
        until: span.end,
        span: Some(span),
        arrived_after: Duration::ZERO,
        sentence_ended_before: None,
        closing: SentenceBoundary::Unknown,
        embedding: None,
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::stt::Hypothesis;

    const SECOND: u64 = canonical_samples(Duration::from_secs(1));

    struct EnglishOnly;

    impl Recognizer for EnglishOnly {
        fn validate_language(
            &self,
            language: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            aria_kit::transcription::english_only("test", language)
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            unreachable!("the saved language is checked before either side is decoded")
        }
    }

    #[test]
    fn a_saved_language_the_loaded_model_lacks_never_falls_back_to_automatic() {
        let cancel = CancelToken::never();
        let japanese = "ja".parse().unwrap();
        assert!(matches!(
            Words::from_engine(Box::new(EnglishOnly), &japanese, &cancel),
            Err(SessionError::Decode(SystemTranscriptionError::Transcription(
                TranscriptionError::UnsupportedLanguage { language, .. }
            ))) if language == "ja"
        ));
        let automatic =
            Words::from_engine(Box::new(EnglishOnly), &Language::Automatic, &cancel).unwrap();
        assert_eq!(automatic.language, &Language::Automatic);
    }

    /// Half a second a word, from `at` seconds on.
    pub(in super::super) fn said(at: u64, text: &str) -> Vec<Word> {
        text.split_whitespace()
            .zip(0..)
            .map(|(text, index)| {
                let start = at * SECOND + index * SECOND / 2;
                Word {
                    text: text.to_owned(),
                    span: start..start + SECOND / 2,
                    is_timed: true,
                }
            })
            .collect()
    }

    fn voice(number: u32, words: usize) -> Vec<Option<Label>> {
        vec![Some(Label::Anonymous(number)); words]
    }

    pub(in super::super) fn heard(
        words: Vec<Word>,
        speakers: Vec<Option<Label>>,
        gaps: Vec<Gap>,
    ) -> Heard {
        both(
            HeardSide {
                words,
                speakers,
                gaps,
            },
            HeardSide::default(),
        )
    }

    pub(in super::super) fn both(theirs: HeardSide, yours: HeardSide) -> Heard {
        Heard::new(theirs, yours, Arc::default())
    }

    pub(in super::super) fn failed(heard: Heard, side: Side) -> Result<Heard, SessionError> {
        let failed = Err(SessionError::Panicked);
        match side {
            Side::Theirs => Heard::of_sides(failed, Ok(heard.yours), heard.vocabulary),
            Side::Yours => Heard::of_sides(Ok(heard.theirs), failed, heard.vocabulary),
        }
    }

    /// Each part starts at a second and has one voice, half a second a word.
    pub(in super::super) fn side(parts: &[(u64, Option<Label>, &str)]) -> HeardSide {
        let mut heard = HeardSide::default();
        for (at, speaker, text) in parts {
            let said = said(*at, text);
            heard.speakers.extend(vec![speaker.clone(); said.len()]);
            heard.words.extend(said);
        }
        heard
    }

    fn texts(lines: &[HeardLine]) -> Vec<(Option<String>, &str)> {
        lines
            .iter()
            .map(|line| {
                let label = line.label.as_ref().map(ToString::to_string);
                (label, line.text.as_str())
            })
            .collect()
    }

    #[test]
    fn a_window_ends_where_it_is_quietest() {
        let mut window = vec![0.3; MAX_WINDOW];
        let quiet = MAX_WINDOW * 3 / 4;
        window[quiet - SECOND as usize / 4..quiet + SECOND as usize / 4].fill(0.001);

        let cut = quietest_point(&window);

        assert!(window[cut].abs() < 0.01, "cut in speech at {cut}");
    }

    #[test]
    fn untimed_words_are_placed_where_somebody_speaks() {
        let speech = [0..100, 300..400];
        let places: Vec<_> = spread(&speech, 4).collect();
        assert_eq!(places, [0..50, 50..100, 300..350, 350..400]);
    }

    #[test]
    fn lines_change_with_the_speaker_and_after_a_long_pause() {
        let words = [
            said(0, "Hello there."),
            said(1, "Hi."),
            said(10, "So then."),
        ]
        .concat();
        let speakers = [voice(1, 2), voice(2, 1), voice(2, 2)].concat();

        let lines = heard(words, speakers, Vec::new()).lines(&[]);

        assert_eq!(
            texts(&lines),
            [
                (Some("Speaker 1".to_owned()), "Hello there."),
                (Some("Speaker 2".to_owned()), "Hi."),
                (Some("Speaker 2".to_owned()), "So then."),
            ]
        );
        assert_eq!(lines[2].from, Duration::from_secs(10));
        assert_eq!(lines[2].to, Duration::from_secs(11));
    }

    fn paused(at: u64) -> Gap {
        Gap {
            at: at * SECOND,
            lasted: Duration::from_secs(40),
            kind: GapKind::Paused,
        }
    }

    #[test]
    fn a_pause_is_marked_between_its_words_and_takes_no_time() {
        let missing = Gap {
            lasted: Duration::from_secs(2),
            kind: GapKind::Missing,
            ..paused(1)
        };
        let words = said(0, "one two three four");

        let lines = heard(words, voice(1, 4), vec![paused(1), missing, paused(2)]).lines(&[]);

        assert_eq!(
            texts(&lines),
            [
                (
                    Some("Speaker 1".to_owned()),
                    "one two [Paused for 40 seconds] [2 seconds of audio missing] three four"
                ),
                (None, "[Paused for 40 seconds]"),
            ]
        );
        let end = Duration::from_secs(2);
        assert_eq!((lines[1].from, lines[1].to), (end, end));
    }

    #[test]
    fn a_line_kept_from_before_keeps_its_mark_to_itself() {
        let words = said(0, "one two three four five six");
        let second = Duration::from_secs(1);
        let taken = [second..2 * second, 3 * second..3 * second].map(|span| on(Side::Theirs, span));

        let lines = heard(words, voice(1, 6), vec![paused(1), paused(3)]).lines(&taken);

        let one = || Some("Speaker 1".to_owned());
        assert_eq!(texts(&lines), [(one(), "one two"), (one(), "five six")]);
    }

    fn on(side: Side, span: Range<Duration>) -> Place {
        Place { side, span }
    }

    fn sided(lines: &[HeardLine]) -> Vec<(Side, u64, &str)> {
        lines
            .iter()
            .map(|line| (line.side, line.from.as_secs(), line.text.as_str()))
            .collect()
    }

    #[test]
    fn both_sides_are_in_order_of_time_and_no_line_has_both() {
        let ana = Some(Label::Anonymous(1));
        let theirs = side(&[
            (0, ana.clone(), "Can you ship it?"),
            (4, ana.clone(), "And when?"),
            (5, ana, "This week?"),
        ]);
        let yours = side(&[(2, None, "I can."), (9, None, "Friday then.")]);

        let lines = both(theirs, yours).lines(&[]);

        assert_eq!(
            sided(&lines),
            [
                (Side::Theirs, 0, "Can you ship it?"),
                (Side::Yours, 2, "I can."),
                (Side::Theirs, 4, "And when? This week?"),
                (Side::Yours, 9, "Friday then."),
            ]
        );
        assert_eq!(lines[1].label, Some(Label::Anonymous(1)));
    }

    #[test]
    fn a_repeat_has_a_line_of_its_own_and_splits_none_of_theirs() {
        let echo = "one two three four five six";
        let theirs = side(&[(0, None, echo), (3, None, "seven eight")]);
        let yours = side(&[(0, None, echo), (3, None, "wait please")]);

        let heard = both(theirs, yours);

        assert_eq!(
            sided(&heard.lines(&[])),
            [
                (Side::Theirs, 0, "one two three four five six seven eight"),
                (Side::Yours, 3, "wait please"),
            ]
        );
        assert_eq!(sided(&heard.repeated_lines(&[])), [(Side::Yours, 0, echo)]);
    }

    #[test]
    fn a_few_words_right_beside_a_repeat_in_its_voice_are_part_of_it() {
        let echo = "one two three four five six";
        let voice = |number| Some(Label::Anonymous(number));
        for (rest, at, speaker, is_rest) in [
            ("garbled bit here", 3, voice(2), true),
            ("this is all mine", 3, voice(2), false),
            ("yes", 3, voice(1), false),
            ("yes", 4, voice(2), false),
            ("yes", 3, None, false),
        ] {
            let theirs = side(&[(0, None, echo)]);
            let yours = side(&[
                (0, speaker.clone().and(voice(2)), echo),
                (at, speaker, rest),
            ]);

            let shown = both(theirs, yours).lines(&[]);

            let is_hidden = !shown.iter().any(|line| line.side == Side::Yours);
            assert_eq!(is_hidden, is_rest, "{rest} at {at}");
        }
    }

    #[test]
    fn a_kept_line_takes_only_words_of_its_own_side() {
        let theirs = side(&[(0, None, "one two three four")]);
        let yours = side(&[(0, None, "red green blue pink")]);
        let second = Duration::from_secs(1);

        let lines = both(theirs, yours).lines(&[on(Side::Yours, Duration::ZERO..second)]);

        assert_eq!(
            sided(&lines),
            [
                (Side::Theirs, 0, "one two three four"),
                (Side::Yours, 1, "blue pink"),
            ]
        );
    }

    #[test]
    fn a_pause_before_your_words_is_marked_on_its_own() {
        let ana = Some(Label::Anonymous(1));
        let mut theirs = side(&[(0, ana.clone(), "one two"), (9, ana, "three")]);
        theirs.gaps = vec![paused(2)];
        let mut yours = side(&[(4, None, "mine")]);
        yours.gaps = vec![Gap {
            at: 3 * SECOND,
            lasted: Duration::from_secs(2),
            kind: GapKind::Missing,
        }];

        assert_eq!(
            sided(&both(theirs, yours).lines(&[])),
            [
                (Side::Theirs, 0, "one two"),
                (Side::Theirs, 2, "[Paused for 40 seconds]"),
                (Side::Yours, 4, "[2 seconds of audio missing] mine"),
                (Side::Theirs, 9, "three"),
            ]
        );
    }

    #[test]
    fn a_side_that_fails_leaves_the_other_its_words() {
        let heard = |theirs, yours| both(side(theirs), side(yours));
        let words = [(0, None, "words")];

        for lost in Side::BOTH {
            let left = failed(heard(&words, &words), lost).unwrap();
            assert_eq!(left.failed(), Some(lost));
            assert!(!left.has_words(lost));
            assert_eq!(left.lines(&[]).len(), 1);
        }
        assert!(failed(heard(&[], &[]), Side::Yours).is_err());
    }

    #[test]
    fn a_word_or_two_inside_a_sentence_never_change_the_speaker() {
        let words = said(0, "we could do that next week. Yeah. Sure thing.");
        let mut speakers = [
            voice(1, 3),
            voice(2, 1),
            voice(1, 2),
            voice(2, 1),
            voice(1, 2),
        ];
        let mut speakers: Vec<_> = speakers.iter_mut().flat_map(std::mem::take).collect();

        steady(&words, &mut speakers);

        let expected = [voice(1, 6), voice(2, 1), voice(1, 2)].concat();
        assert_eq!(speakers, expected);
    }
}
