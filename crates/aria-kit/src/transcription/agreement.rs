use std::collections::VecDeque;
use std::time::Duration;

use crate::audio::{RecordingReader, canonical_duration, canonical_samples};
use crate::cancel::CancelToken;
use crate::primitives::error_chain;

use super::layer::{
    SpokenParts, SpokenWords, WrittenNumber, continues_written_number, hyphenated_letters,
    is_capital, is_number_prefix, open_number_start, split_number_start, trailing_number_start,
};
use super::sentences::{HeardBoundary, ends_sentence, without_closing_mark};
use super::{
    ChunkStep, Horizon, Hypothesis, Ordinals, Pull, Pulled, SILENCE_FLOOR, TimedWord, Transcript,
    TranscriptSegment, TranscriptUpdate, TranscriptionError, check_cancelled,
};

mod decode;
mod delivered;
mod doubt;
mod loudness;
mod opening;
mod skipped;
#[cfg(test)]
mod tests;
mod window;

use delivered::{Delivered, Retiming};
use doubt::{Doubt, JoinedRest, SettledBy};
use loudness::{FrameGrid, Loudness, Pause};
use opening::Opening;
pub use window::WindowOpening;

/// Sets the decode interval, the required matches and the buffer limit.
#[derive(Clone, Copy)]
pub struct Cadence {
    stride_samples: usize,
    max_buffer_samples: usize,
    predictions: u8,
}

impl Cadence {
    pub const fn from_millis(stride_millis: usize, max_buffer_millis: usize) -> Self {
        assert!(stride_millis > 0, "a stride must advance the buffer");
        assert!(
            stride_millis < max_buffer_millis,
            "a buffer must hold more than one stride"
        );
        Self {
            stride_samples: canonical_samples(Duration::from_millis(stride_millis as u64)) as usize,
            max_buffer_samples: canonical_samples(Duration::from_millis(max_buffer_millis as u64))
                as usize,
            predictions: 2,
        }
    }

    pub const fn with_agreement(self, stride_ms: u16, predictions: u8) -> Option<Self> {
        let stride_samples = canonical_samples(Duration::from_millis(stride_ms as u64)) as usize;
        if stride_samples == 0 || stride_samples >= self.max_buffer_samples || predictions < 2 {
            return None;
        }
        Some(Self {
            stride_samples,
            predictions,
            ..self
        })
    }

    /// How many samples of new audio each decode waits for.
    pub const fn stride_samples(&self) -> usize {
        self.stride_samples
    }

    pub const fn max_buffer_samples(&self) -> usize {
        self.max_buffer_samples
    }
}

/// One trim-search frame: 512 samples, about 32 ms of speech.
const TRIM_FRAME_SAMPLES: usize = 512;
/// Heard words a decode may lose and still count as a revision rather than
/// a dropped window.
const TOLERATED_LOSS: usize = 2;
/// Frames a word's timing reaches either side of itself. Timings are coarse,
/// and a word's edges blur into its neighbours.
const HEARD_MARGIN_FRAMES: usize = 3;
/// How far before the last delivered word's end a cap cut lands, so the
/// next buffer hears that word whole rather than a fragment of it: 240 ms,
/// past a timing's error and most of a short word.
const CUT_OVERLAP_SAMPLES: u64 = canonical_samples(Duration::from_millis(240));
/// How early a decode may time a word.
const EARLY_TIMING_SAMPLES: u64 = canonical_samples(Duration::from_millis(240));
/// Delivered words the next buffer keeps in mind, so the ones its opening
/// hears again are not said twice.
const CARRIED_WORDS: usize = 4;
/// How many words a new buffer's decode may open with before a delivered
/// word: a fragment of the cut word, or a junk word.
const REPEAT_REACH: usize = 2;
/// More words in the span than anyone speaks, so the decode invented them.
/// Fast speech fits eight short words in 700 ms.
const CRAMMED_WORDS: usize = 8;
const CRAMMED_SPAN_SAMPLES: u64 = canonical_samples(Duration::from_millis(500));

const RESTORE_ANCHOR_WORDS: usize = 4;
const RESTORE_MIN_MISSING_WORDS: usize = 3;
const RESTORE_TIMING_TOLERANCE_SAMPLES: u64 = canonical_samples(Duration::from_millis(240));
const RESTORE_MARGIN_SAMPLES: u64 = canonical_samples(Duration::from_millis(96));
/// A cut the decodes still reach back past.
struct Lookback {
    /// Where its decodes open. Fixed at the cut: the buffer's speech level
    /// changes as it grows, and a start found again would move with it.
    from: u64,
    /// How the latest decode wrote the last word before the cut.
    boundary_at_cut: Option<HeardBoundary>,
}

#[derive(Clone, Copy)]
struct LookbackWindow {
    from: u64,
    pause_end: Option<u64>,
}

/// Drives a growing buffer of audio through [`Agreement`] and delivers what
/// it confirms, one segment per step.
pub struct AgreementState {
    cadence: Cadence,
    opening: WindowOpening,
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    pub(super) speech: Option<std::sync::Arc<crate::voice_activity::SpeechMap>>,
    /// Where reading starts. No audio before it was ever read, so a
    /// lookback never reaches behind it.
    read_from: u64,
    buffer: Buffer,
    /// Stream position the last decode reached.
    decoded_end: u64,
    transcript: Vec<String>,
    /// Segments waiting for later calls, so a step carries one segment
    /// even when a trim or an ending produces more than one.
    pending_segments: VecDeque<TranscriptSegment>,
    pending_preview: Option<(String, std::ops::Range<u64>)>,
    finished: bool,
    /// The engine times no words, so a lookback can't be split off. Every
    /// buffer from here on decodes alone.
    untimed: bool,
    /// Sustained speech peak seen across this stream, so adaptive thresholds
    /// help quiet speakers without amplifying long pauses after normal speech.
    press_peak: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DecodedWindow {
    from: u64,
    to: u64,
    silence: usize,
}

/// A cut or a skip replaces it whole.
struct Buffer {
    /// The loudest frame of the pause the buffer opened in. Until sound
    /// breaks that pause, the buffer's decodes are ignored.
    pause_level: Option<f32>,
    /// Where the skipped speech begins that the buffer was cut to hear
    /// again, or that it opened too near to cut before. What is still
    /// unheard from there to the next heard word is sound, not speech, and
    /// holds no word back.
    reheard_skipped: Option<u64>,
    last_window: Option<DecodedWindow>,
    agreement: Agreement,
}

impl Buffer {
    fn new(start: u64, cadence: Cadence) -> Self {
        Self {
            pause_level: None,
            reheard_skipped: None,
            last_window: None,
            agreement: Agreement {
                start,
                confirmation: Confirmation::new(cadence.predictions),
                ..Agreement::default()
            },
        }
    }

    fn start(&self) -> u64 {
        self.agreement.start
    }

    fn pause(&self, loudness: &Loudness) -> BufferPause {
        let Some(level) = self.pause_level else {
            return BufferPause::None;
        };
        match loudness.end_of_pause(level) {
            Some(offset) => BufferPause::BrokenAt(self.start() + offset as u64),
            None => BufferPause::Unbroken,
        }
    }
}

/// Decodes `audio` with `silence` samples of silence before it. Word timings
/// count from the start of `audio`. A word timed well inside the silence is
/// dropped, since nobody spoke there. One that ends just before `audio` is
/// its first word, timed early.
pub fn decode_after_silence(
    audio: &[f32],
    silence: usize,
    decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
) -> Result<Hypothesis, TranscriptionError> {
    decode_after_silence_with_tolerance(
        audio,
        silence,
        canonical_duration(EARLY_TIMING_SAMPLES),
        decode,
    )
}

/// Valid word times exclude the padding. A first word kept entirely
/// inside the padding has zero duration at the start of `audio`.
fn decode_after_silence_with_tolerance(
    audio: &[f32],
    silence: usize,
    first_word_tolerance: Duration,
    decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
) -> Result<Hypothesis, TranscriptionError> {
    if silence == 0 {
        return decode(audio);
    }
    let mut window = Vec::with_capacity(silence + audio.len());
    window.resize(silence, 0.0);
    window.extend_from_slice(audio);
    let mut hypothesis = decode(&window)?;
    let whole = 0..window.len() as u64;
    if hypothesis.words().is_empty()
        || hypothesis
            .words()
            .iter()
            .any(|word| word.span_in(whole.clone()).is_err())
    {
        return Ok(hypothesis);
    }
    let shift = canonical_duration(silence as u64).as_secs_f32();
    let keep = |idx: usize, word: &TimedWord| {
        word.end > shift
            || (idx == 0
                && !first_word_tolerance.is_zero()
                && word.end >= shift - first_word_tolerance.as_secs_f32())
    };
    if !hypothesis.words.iter().enumerate().all(|(i, w)| keep(i, w)) {
        let mut text = String::with_capacity(hypothesis.text.len());
        let mut texts = hypothesis.text.split_whitespace().enumerate();
        let mut provisional = None;
        let mut kept = 0;
        hypothesis.words.retain(|word| {
            let (i, part) = texts.next().expect("hypothesis pairs words and timings");
            if !keep(i, word) {
                return false;
            }
            if provisional.is_none() && hypothesis.provisional_from.is_some_and(|from| i >= from) {
                provisional = Some(kept);
            }
            if kept > 0 {
                text.push(' ');
            }
            text.push_str(part);
            kept += 1;
            true
        });
        hypothesis.text = text;
        hypothesis.provisional_from = provisional;
    }
    for word in &mut hypothesis.words {
        word.start = (word.start - shift).max(0.0);
        word.end = (word.end - shift).max(0.0);
    }
    Ok(hypothesis)
}

/// The pause a buffer was cut in.
#[derive(Clone, Copy)]
enum BufferPause {
    None,
    Unbroken,
    BrokenAt(u64),
}

/// What the audio ahead allows the next decode.
enum Stride {
    /// A decode of the buffer up to here.
    Through(u64),
    /// Capture ended and nothing new arrived: what remains is the tail.
    Tail,
    /// The pull's horizon allows no full stride more, or it ends where
    /// decoding last stopped.
    Bounded,
    /// The speech heard ended at this position, and was all decoded.
    Ended(u64),
}

impl AgreementState {
    pub(super) fn new(cadence: Cadence, opening: WindowOpening) -> Self {
        Self {
            cadence,
            opening,
            #[cfg(all(feature = "silero", not(target_family = "wasm")))]
            speech: None,
            read_from: 0,
            buffer: Buffer::new(0, cadence),
            decoded_end: 0,
            transcript: Vec::new(),
            pending_segments: VecDeque::new(),
            pending_preview: None,
            finished: false,
            untimed: false,
            press_peak: 0.0,
        }
    }

    pub(super) fn continue_after_conflicts(&mut self) {
        self.buffer.agreement.doubt.deliver_later_speech();
    }

    /// Whether a skip is allowed: only while nothing was decoded since
    /// reading last started, so a skip loses no heard word.
    pub(super) fn skips(&self) -> bool {
        !self.finished && self.decoded_end == self.read_from && self.pending_segments.is_empty()
    }

    /// Starts afresh at `at`, past the speech heard so far, as a buffer
    /// that opens there. Only asked when [`Self::skips`] allows it.
    pub(super) fn skip_before(&mut self, at: u64) {
        self.read_from = at;
        let doubt = std::mem::take(&mut self.buffer.agreement.doubt);
        self.buffer = Buffer::new(at, self.cadence);
        self.buffer.agreement.doubt = doubt;
        self.decoded_end = at;
        self.pending_preview = None;
    }

    pub(super) fn decoded_to(&self) -> u64 {
        self.decoded_end
    }

    pub(super) fn has_pending_words(&self) -> bool {
        !self.pending_segments.is_empty() || self.buffer.agreement.has_waiting_words()
    }

    /// The earliest position a reader may still need. Never decreases: a
    /// cut lands at or after the opening, so the next lookback starts no
    /// earlier. A cap-forced trim moves the opening past a segment nobody
    /// has taken yet, whose reader still wants its audio. A reader also
    /// wants the audio of a word waiting for a second decode, which a
    /// lookback decode may time before the buffer.
    pub(super) fn retained_from(&self) -> u64 {
        let pending = self
            .pending_segments
            .iter()
            .filter_map(TranscriptSegment::source_window)
            .map(|span| span.start);
        let agreement = &self.buffer.agreement;
        let waiting = agreement
            .waiting()
            .iter()
            .flat_map(|word| word.span.iter().chain(&word.inferred_from))
            .map(|span| span.start);
        // A later spelling can reuse the source of a letter carried across a cut.
        let carried = agreement
            .delivered
            .words()
            .iter()
            .filter_map(|word| word.inferred_from.as_ref())
            .map(|span| span.start);
        waiting
            .chain(carried)
            .chain(pending)
            .fold(self.lookback_reach(self.buffer.start()), u64::min)
    }

    fn lookback_reach(&self, cut: u64) -> u64 {
        if self.untimed {
            return cut;
        }
        cut.saturating_sub(self.opening.longest_lookback())
            .max(self.read_from)
    }

    /// Where the buffer's lookback decodes open, never before the audio
    /// kept for it. Once the engine times no words, none is kept.
    fn lookback_from(&self) -> Option<u64> {
        let lookback = self.buffer.agreement.lookback_from()?;
        let from = lookback.max(self.lookback_reach(self.buffer.start()));
        (from < self.buffer.start()).then_some(from)
    }

    fn lookback_before(&self, cut: u64, recording: &RecordingReader, loudness: &Loudness) -> u64 {
        if self.untimed {
            return cut;
        }
        let reach = self.lookback_reach(cut).max(recording.held_from());
        let before = recording.span(reach..cut);
        reach + self.opening.lookback_in(before, loudness) as u64
    }

    #[cfg(test)]
    pub(super) fn next_finalized_with(
        &mut self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        self.next_with(recording, cancel, false, decode)
    }

    #[cfg(test)]
    pub(super) fn next_with(
        &mut self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        previews: bool,
        decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        let pull = Pull {
            previews,
            horizon: Horizon::Unbounded,
        };
        Ok(self
            .next_within(recording, &mut Ordinals::default(), cancel, pull, decode)?
            .map(|pulled| match pulled {
                Pulled::Update(step) => step,
                Pulled::AtHorizon => unreachable!("an unbounded pull has no horizon"),
            }))
    }

    pub(super) fn next_within(
        &mut self,
        recording: &mut RecordingReader,
        ordinals: &mut Ordinals,
        cancel: &CancelToken,
        pull: Pull,
        mut decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<Pulled<ChunkStep>>, TranscriptionError> {
        let previews = pull.previews;
        if previews {
            check_cancelled(cancel)?;
        }
        if let Some(segment) = self.pending_segments.pop_front() {
            return Ok(Some(Pulled::Update(ChunkStep {
                update: Some(TranscriptUpdate::Finalized(segment)),
                transcript: None,
            })));
        }
        if let Some((text, source_window)) = self.pending_preview.take()
            && previews
        {
            return Ok(Some(Pulled::Update(ChunkStep {
                update: Some(TranscriptUpdate::Provisional {
                    text,
                    source_window: Some(source_window),
                }),
                transcript: None,
            })));
        }
        if self.finished {
            self.buffer.agreement.check_resolved()?;
            return Ok(None);
        }
        loop {
            let step = match self.await_stride(recording, cancel, pull.horizon)? {
                Stride::Through(available) => {
                    let closing = recording.reached_end() && available == recording.held_to();
                    self.step(
                        recording,
                        ordinals,
                        available,
                        closing,
                        pull.horizon,
                        cancel,
                        &mut decode,
                    )?
                }
                Stride::Tail if self.can_decode_the_end_again() => self.step(
                    recording,
                    ordinals,
                    self.decoded_end,
                    true,
                    pull.horizon,
                    cancel,
                    &mut decode,
                )?,
                Stride::Tail => {
                    self.finish_after(recording, ordinals, None, None, cancel, &mut decode)?
                }
                Stride::Bounded => return Ok(Some(Pulled::AtHorizon)),
                Stride::Ended(at) => self.end(recording, ordinals, at, cancel, &mut decode)?,
            };
            // Every stride's provisional text goes out, changed or not. The caller
            // decides what is worth showing.
            if previews {
                let text = self.buffer.agreement.preview();
                let source_window = self.buffer.start()..self.decoded_end;
                let finalized = step.as_ref().is_some_and(|step| {
                    matches!(step.update, Some(TranscriptUpdate::Finalized(_)))
                });
                if finalized {
                    self.pending_preview = Some((text, source_window));
                } else {
                    let mut step = step.unwrap_or(ChunkStep {
                        update: None,
                        transcript: None,
                    });
                    step.update = Some(TranscriptUpdate::Provisional {
                        text,
                        source_window: Some(source_window),
                    });
                    return Ok(Some(Pulled::Update(step)));
                }
            }
            if let Some(step) = step {
                return Ok(Some(Pulled::Update(step)));
            }
        }
    }

    /// Whether a closing pad can still place waiting words, or settle a doubt
    /// about audio it hears again.
    fn can_decode_the_end_again(&self) -> bool {
        let agreement = &self.buffer.agreement;
        let from = agreement.lookback_from().unwrap_or(self.buffer.start());
        self.opening.closing_pad() > 0
            && self.buffer.last_window.is_none_or(|last| last.silence == 0)
            && (agreement.has_waiting_words() || agreement.doubt.can_settle_after(from))
    }

    /// Waits for one more stride of audio within `horizon`, and says what
    /// the next decode may read.
    fn await_stride(
        &self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        horizon: Horizon,
    ) -> Result<Stride, TranscriptionError> {
        check_cancelled(cancel)?;
        // A stride can reach the end before the detector confirms it.
        // Replaying it sooner could confirm a word twice on the same audio.
        if horizon == Horizon::EndsAt(self.decoded_end)
            && self.opening.closing_pad() > 0
            && self
                .buffer
                .last_window
                .is_some_and(|last| last.silence == 0)
        {
            return Ok(Stride::Through(self.decoded_end));
        }
        let stride_end = self.decoded_end + self.cadence.stride_samples as u64;
        let (target, limit) = match horizon {
            Horizon::Unbounded => (stride_end, u64::MAX),
            // Audio past the horizon may still be on its way, so waiting
            // here for a full stride could wait on capture.
            Horizon::Before(at) if stride_end > at => return Ok(Stride::Bounded),
            Horizon::Before(at) => (stride_end, at),
            Horizon::MayEndAt(at) if self.decoded_end >= at => return Ok(Stride::Bounded),
            // Nothing decoded since the last end or skip: nothing to end.
            Horizon::EndsAt(at) if self.decoded_end >= at && self.decoded_end == self.read_from => {
                return Ok(Stride::Bounded);
            }
            Horizon::EndsAt(at) if self.decoded_end >= at => return Ok(Stride::Ended(at)),
            Horizon::MayEndAt(at) | Horizon::EndsAt(at) => (stride_end.min(at), at),
        };
        recording
            .fill_through(target)
            .map_err(TranscriptionError::Capture)?;
        check_cancelled(cancel)?;
        // The cap bounds a decode that fell behind capture; without it a
        // finished recording decodes as one window.
        let buffer_end = self.buffer.start() + self.cadence.max_buffer_samples as u64;
        let available = recording.held_to().min(buffer_end).min(limit);
        if available == self.decoded_end && recording.reached_end() {
            return Ok(Stride::Tail);
        }
        Ok(Stride::Through(available))
    }

    fn decode_window(
        &mut self,
        recording: &RecordingReader,
        window: DecodedWindow,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Decoded, TranscriptionError> {
        let span = window.from..window.to;
        self.buffer.last_window = Some(window);
        // A buffer cut can leave only the closing silence of an utterance.
        #[cfg(all(feature = "silero", not(target_family = "wasm")))]
        if let Some(speech) = &self.speech
            && !speech.is_broken()
            && (speech.is_finished() || speech.reached() >= span.end)
            && speech.speech(&span) == 0
        {
            return Ok(Decoded::default());
        }
        let hypothesis = decode_after_silence_with_tolerance(
            recording.span(span),
            window.silence,
            self.opening.first_word_tolerance(),
            decode,
        )?;
        check_cancelled(cancel)?;
        if hypothesis.words().is_empty() && !hypothesis.as_str().is_empty() {
            self.untimed = true;
        }
        Ok(self.words_of(&hypothesis, window.from, window.to))
    }

    /// One decode of the buffer up to `available`. A `closing` decode
    /// releases every word still waiting. `None` when it delivered nothing.
    #[allow(
        clippy::too_many_arguments,
        reason = "the decode's reach, plus the operation's ordinals, cancel and decoder it runs with"
    )]
    fn step(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        available: u64,
        closing: bool,
        horizon: Horizon,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        // Audio that landed while the previous decode was running.
        // `fill_through` waits for one stride, so anything past that
        // piled up behind the decoder — and a decode covering four
        // strides of audio emits four strides of words at once, which
        // is what a reader sees as a sentence arriving whole.
        let behind =
            available.saturating_sub(self.decoded_end + self.cadence.stride_samples as u64);
        self.decoded_end = available;
        let loudness = Loudness::of_with_peak(
            recording.span(self.buffer.start()..available),
            &mut self.press_peak,
        );
        let pause = self.buffer.pause(&loudness);
        // The decode opens on the lookback until the buffer has delivered
        // its first words.
        let decode_from = match self.lookback_from() {
            Some(from) => from,
            None => self.buffer.start() + self.opening.buffer_in(pause, horizon, &loudness) as u64,
        };
        // The width this step handed the model, read before the trim moves
        // the buffer on.
        let decoded = available - decode_from;

        // The detector may confirm the end without another decode of this window.
        let at_end =
            matches!(horizon, Horizon::MayEndAt(at) | Horizon::EndsAt(at) if at == available);
        let silence = if closing || at_end {
            self.opening.closing_pad()
        } else {
            0
        };
        let window = DecodedWindow {
            from: decode_from,
            to: available,
            silence,
        };
        let first_decode = self.buffer.last_window.is_none();
        let (heard, decode_ms) =
            timed(|| self.decode_buffer(recording, window, pause, closing, cancel, decode));
        let heard = heard?;
        let heard_count = heard.words().len();
        let buffer_start = self.buffer.start();
        let opening = self.skipped_opening();
        let reheard = self.buffer.reheard_skipped;
        let untimed = self.untimed;
        let mut skipped = None;
        let decode_window = if window.silence > 0 {
            DecodeWindow::ClosingPad
        } else {
            DecodeWindow::Stride
        };
        let trailing_pause = |last: &Word| match &last.span {
            Some(span) if !untimed => {
                let frames = FrameGrid::new(buffer_start);
                loudness.has_pause_after(frames.index(span.start)..frames.past(span.end))
            }
            _ => loudness.trailing_pause().is_some(),
        };
        let (confirmed, standing) = self.buffer.agreement.agree_in(
            heard,
            decode_window,
            trailing_pause,
            |through, undelivered| {
                skipped = (!untimed)
                    .then(|| {
                        skipped_past(
                            &loudness,
                            buffer_start,
                            through,
                            opening,
                            reheard,
                            undelivered,
                        )
                    })
                    .flatten();
                skipped
            },
        );
        if heard_count == 0 && !untimed {
            skipped = skipped_past(
                &loudness,
                buffer_start,
                self.buffer.agreement.delivered.through(),
                opening,
                reheard,
                &[],
            );
        }
        let confirmed = self.commit(ordinals, confirmed);
        // Relative to this decode's window, so it is read before the trim
        // moves the window on.
        let skipped_in_window = skipped.map(|at| at - self.buffer.start());
        let step = if closing {
            self.finish_after(
                recording,
                ordinals,
                confirmed,
                Some((&loudness, pause)),
                cancel,
                decode,
            )?
        } else {
            let is_full =
                self.decoded_end - self.buffer.start() >= self.cadence.max_buffer_samples as u64;
            let tail = match self.buffer.agreement.withheld_from().filter(|_| is_full) {
                Some(from) if from <= self.buffer.start() => {
                    return self.finish_after(recording, ordinals, confirmed, None, cancel, decode);
                }
                Some(from) => {
                    let lookback = self.lookback_before(from, recording, &loudness);
                    self.buffer = Buffer {
                        pause_level: None,
                        reheard_skipped: None,
                        last_window: None,
                        agreement: self
                            .buffer
                            .agreement
                            .next_buffer_keeping_waiting(from, lookback),
                    };
                    None
                }
                None => self.trim_when_due(
                    recording,
                    ordinals,
                    &loudness,
                    pause,
                    first_decode,
                    standing,
                ),
            };
            self.release_segments(confirmed.into_iter().chain(tail))
                .map(|segment| ChunkStep {
                    update: Some(TranscriptUpdate::Finalized(segment)),
                    transcript: None,
                })
        };
        let released = step.as_ref().and_then(|step| match &step.update {
            Some(TranscriptUpdate::Finalized(segment)) => Some(segment),
            _ => None,
        });
        log_step(
            decoded,
            decode_ms,
            behind,
            heard_count,
            skipped_in_window,
            released.into_iter().chain(self.pending_segments.iter()),
            standing == Standing::Settled,
        );
        Ok(step)
    }

    /// The decode's words at their stream positions, untimed when timings
    /// do not align. A lookback decode keeps only the buffer's own words,
    /// and reads the cut from the one before them. Empty when none can go
    /// out.
    fn decode_buffer(
        &mut self,
        recording: &RecordingReader,
        window: DecodedWindow,
        pause: BufferPause,
        closing: bool,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Decoded, TranscriptionError> {
        let decoded = self.decode_window(recording, window, cancel, decode)?;
        let pause_end = match pause {
            BufferPause::None => None,
            BufferPause::Unbroken => {
                tracing::debug!("buffer holds only the pause; decode ignored");
                return Ok(Decoded::default());
            }
            BufferPause::BrokenAt(at) => Some(at),
        };
        let decoded = if window.from < self.buffer.start() {
            let lookback = LookbackWindow {
                from: window.from,
                pause_end,
            };
            match self
                .buffer
                .agreement
                .split_lookback(decoded, lookback, closing)
            {
                Ok(decoded) => decoded,
                Err(UntimedLookback) => {
                    // This buffer may end before another stride can recover the words.
                    tracing::debug!("lookback decode has an untimed word; buffers decode alone");
                    self.untimed = true;
                    let alone = DecodedWindow {
                        from: self.buffer.start(),
                        ..window
                    };
                    self.decode_window(recording, alone, cancel, decode)?
                }
            }
        } else {
            decoded
        };
        if crammed(decoded.words()) {
            tracing::debug!(words = decoded.words().len(), "decode invented words");
            return Ok(Decoded::default());
        }
        Ok(decoded)
    }

    fn words_of(&self, hypothesis: &Hypothesis, from: u64, to: u64) -> Decoded {
        let texts: Vec<&str> = hypothesis.as_str().split_whitespace().collect();
        let mut spans = self
            .spans_of(hypothesis, from, to, texts.len())
            .map(Vec::into_iter);
        let words = texts
            .iter()
            .map(|text| Word::new(*text, spans.as_mut().and_then(Iterator::next)))
            .collect();
        Decoded::new(words, hypothesis.provisional_from())
    }

    /// Where each word sits in the decoded audio, which opened at `from`.
    /// A decode with any impossible timing counts as untimed: its text
    /// still agrees.
    fn spans_of(
        &self,
        hypothesis: &Hypothesis,
        from: u64,
        to: u64,
        words: usize,
    ) -> Option<Vec<std::ops::Range<u64>>> {
        if hypothesis.words().len() != words {
            return None;
        }
        let spans: Result<Vec<_>, TranscriptionError> = hypothesis
            .words()
            .iter()
            .map(|word| word.span_in(from..to))
            .collect();
        spans
            .inspect_err(|error| {
                tracing::debug!(error = %error_chain(error), "decode timings are impossible; heard untimed");
            })
            .ok()
    }

    fn commit(
        &mut self,
        ordinals: &mut Ordinals,
        segment: Option<TranscriptSegment>,
    ) -> Option<TranscriptSegment> {
        let mut segment = segment?;
        // A word kept from a lookback decode may open before the buffer.
        let from = segment
            .source_spans()
            .map(|span| span.start)
            .fold(self.buffer.start(), u64::min);
        segment.source_window = Some(from..self.decoded_end);
        ordinals.number(&mut segment);
        self.transcript.push(segment.as_str().to_owned());
        if let Some(reheard) = self.buffer.reheard_skipped
            && segment.span().is_some_and(|span| span.end > reheard)
        {
            self.buffer.reheard_skipped = None;
        }
        Some(segment)
    }

    /// Returns the tail a cap cut delivers unconfirmed.
    fn trim_when_due(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        loudness: &Loudness,
        opened_in: BufferPause,
        first_decode: bool,
        standing: Standing,
    ) -> Option<TranscriptSegment> {
        let pause = match standing {
            Standing::Ignored => None,
            Standing::Current | Standing::PastSkipped(_) => self.pause_past_delivered(loudness),
            // A further stride added no words: a pause, or a word the model
            // holds back until it hears its end. Without a delivered word to
            // place the pause, only a pause the buffer ends in tells them
            // apart. Nothing waits to carry past it.
            Standing::Settled => self
                .pause_past_delivered(loudness)
                .or_else(|| loudness.trailing_pause()),
        };
        if let Some(pause) = pause {
            let cut = self.buffer.start() + pause.at as u64;
            let lookback = self.lookback_before(cut, recording, loudness);
            let agreement = self
                .buffer
                .agreement
                .next_buffer_keeping_waiting(cut, lookback);
            self.buffer = Buffer {
                pause_level: Some(pause.level),
                reheard_skipped: None,
                last_window: None,
                agreement,
            };
            return None;
        }
        if let Standing::PastSkipped(skipped) = standing
            && self.rehear_skipped(skipped, recording, loudness)
        {
            return None;
        }
        if self.decoded_end - self.buffer.start() >= self.cadence.max_buffer_samples as u64 {
            return self.cap_cut(recording, ordinals, loudness, opened_in, first_decode);
        }
        None
    }

    /// The pause after the last delivered word's sound, ending before any
    /// word still waiting. Every word before it is out and none after it
    /// is, so a cut there repeats and drops nothing, wherever strides end.
    /// Timings only bound the pause. A word's end often runs into the
    /// silence after it, and the next word's start into the silence before
    /// it. `None` unless the last delivered word is timed inside the
    /// buffer, since the loudness holds no frame before the opening.
    fn pause_past_delivered(&self, loudness: &Loudness) -> Option<Pause> {
        let last = self
            .buffer
            .agreement
            .delivered
            .last()?
            .span
            .as_ref()
            .filter(|span| span.start >= self.buffer.start())?;
        let until = match self.buffer.agreement.waiting().first() {
            Some(word) => word.span.as_ref()?.start,
            None => self.decoded_end,
        };
        if until < last.end {
            return None;
        }
        let frames = FrameGrid::new(self.buffer.start());
        loudness.pause_after(
            frames.index(last.start)..frames.past(last.end),
            frames.index(until),
        )
    }

    /// The cut must advance the buffer even without a pause.
    fn cap_cut(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        loudness: &Loudness,
        opened_in: BufferPause,
        first_decode: bool,
    ) -> Option<TranscriptSegment> {
        let skipped = self
            .skipped_speech(loudness)
            .filter(|&at| at.saturating_sub(CUT_OVERLAP_SAMPLES) > self.buffer.start());
        let agreement = &mut self.buffer.agreement;
        let (tail, deferred_cut, waiting_from) = if !self.untimed
            && let Some((prefix, cut)) = agreement.deferred_cap_cut(first_decode, loudness, skipped)
        {
            (agreement.deliver(prefix), Some(cut), None)
        } else {
            let (tail, waiting_from) = agreement.take_cap_tail(skipped);
            (tail, None, waiting_from)
        };
        let tail = self.commit(ordinals, tail);
        let cut = deferred_cut
            .or_else(|| self.cut_before(skipped))
            .unwrap_or(self.decoded_end)
            .min(waiting_from.unwrap_or(self.decoded_end));
        // A pause nobody has broken since the last pause cut is still the
        // same pause, cap or no cap. Its level follows the room, so noise
        // that creeps up over many caps stays the pause.
        let pause_level = match opened_in {
            BufferPause::Unbroken => self
                .buffer
                .pause_level
                .map(|level| level.max(loudness.loudest)),
            BufferPause::None | BufferPause::BrokenAt(_) => None,
        };
        let lookback = self.lookback_before(cut, recording, loudness);
        let agreement = if deferred_cut.is_some() || waiting_from.is_some() {
            self.buffer
                .agreement
                .next_buffer_keeping_waiting(cut, lookback)
        } else {
            self.buffer.agreement.next_buffer(cut, lookback)
        };
        self.buffer = Buffer {
            pause_level,
            reheard_skipped: skipped,
            last_window: None,
            agreement,
        };
        tail
    }

    /// Where a cut lands so the next buffer hears the last delivered word
    /// whole and opens before `skipped`. `None` when both lie too near the
    /// opening to cut before.
    fn cut_before(&self, skipped: Option<u64>) -> Option<u64> {
        [self.buffer.agreement.delivered.through(), skipped]
            .into_iter()
            .flatten()
            .map(|through| through.saturating_sub(CUT_OVERLAP_SAMPLES))
            .filter(|&through| through > self.buffer.start())
            .min()
    }

    /// Two decodes agreed on words past `skipped`, and neither named a
    /// word in it. The buffer is cut before it, as at the cap, and one more
    /// decode hears it. When that decode's window opens later, it can hear
    /// speech a long window skipped. What it leaves unheard too is laughter
    /// or music, which would hold every word after it until the cap. A
    /// buffer that opened too near it to cut before has had that hearing.
    ///
    /// The words past it stay waiting: a decode that names nothing before
    /// them confirms them, and speech that ends first still delivers them.
    fn rehear_skipped(
        &mut self,
        skipped: u64,
        recording: &RecordingReader,
        loudness: &Loudness,
    ) -> bool {
        let Some(mut cut) = self.cut_before(Some(skipped)) else {
            self.buffer.reheard_skipped = Some(skipped);
            return true;
        };
        // A word before the gap can still need another match. The lookback
        // discards words starting before the cut when it has no anchor.
        if let Some(span) = self
            .buffer
            .agreement
            .waiting()
            .first()
            .and_then(|word| word.span.as_ref())
        {
            cut = cut.min(span.start);
            if cut <= self.buffer.start() {
                return false;
            }
        }
        let lookback = self.lookback_before(cut, recording, loudness);
        let agreement = self
            .buffer
            .agreement
            .next_buffer_keeping_waiting(cut, lookback);
        self.buffer = Buffer {
            pause_level: None,
            reheard_skipped: Some(skipped),
            last_window: None,
            agreement,
        };
        true
    }

    /// Nothing within a stride of the opening counts, or a buffer the model
    /// keeps skipping the start of would never move on. A buffer that opened
    /// in a pause starts on no sound, so all its speech counts, or the words
    /// after a skipped first word would go out ahead of it.
    fn skipped_opening(&self) -> u64 {
        match self.buffer.pause_level {
            Some(_) => self.buffer.start(),
            None => self.buffer.start() + self.cadence.stride_samples as u64,
        }
    }

    fn skipped_speech(&self, loudness: &Loudness) -> Option<u64> {
        if self.untimed {
            return None;
        }
        let undelivered = self.buffer.agreement.undelivered_timed()?;
        skipped_past(
            loudness,
            self.buffer.start(),
            self.buffer.agreement.delivered.through(),
            self.skipped_opening(),
            self.buffer.reheard_skipped,
            undelivered,
        )
    }

    /// End-of-stream skipped speech: no later stride can stall on opening
    /// audio, so scanning starts at delivered speech (or buffer start).
    /// `reheard_skipped` only masks frames once this buffer has been decoded.
    fn skipped_speech_at_end(&self, loudness: &Loudness) -> Option<u64> {
        if self.untimed || loudness.loudest <= loudness.floor {
            return None;
        }
        let undelivered = self.buffer.agreement.undelivered_timed()?;
        let reheard = self.buffer.last_window.and(self.buffer.reheard_skipped);
        skipped_past(
            loudness,
            self.buffer.start(),
            self.buffer.agreement.delivered.through(),
            self.buffer.start(),
            reheard,
            undelivered,
        )
    }

    fn release_segments(
        &mut self,
        segments: impl IntoIterator<Item = TranscriptSegment>,
    ) -> Option<TranscriptSegment> {
        let mut iter = segments.into_iter();
        let first = iter.next();
        self.pending_segments.extend(iter);
        first
    }

    fn finish_in_doubt(
        &mut self,
        segments: Vec<TranscriptSegment>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        self.finished = true;
        if segments.is_empty() {
            self.buffer.agreement.check_resolved()?;
        }
        Ok(self.release_segments(segments).map(|segment| ChunkStep {
            update: Some(TranscriptUpdate::Finalized(segment)),
            transcript: None,
        }))
    }

    /// The speech heard ended, and every decode of it is done: sends out
    /// the words still waiting, then starts afresh where decoding stopped.
    ///
    /// When the last decode was ignored, only the waiting words it said
    /// again go out. It heard their audio and the closing silence after
    /// it, so a word only an older decode named was named as a recognizer
    /// names words in noise. An empty last decode counts here, unlike at
    /// the end of a recording. A decoder that fell behind still heard them
    /// in its last decode, so they go out.
    fn end(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        at: u64,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        let segments = if matches!(self.buffer.agreement.waiting_words, WaitingWords::Heard)
            && self.decoded_end.min(at) > self.buffer.start()
        {
            self.drain_closing(recording, ordinals, None, Some(at), cancel, decode)?
        } else {
            let tail = self.buffer.agreement.take_end(at);
            self.commit(ordinals, tail).into_iter().collect()
        };
        if self.buffer.agreement.doubt.withheld_from().is_some() {
            return self.finish_in_doubt(segments);
        }
        // What the decodes heard past the end, or left out, stays out of
        // the provisional text too.
        self.skip_before(self.decoded_end);
        Ok(self.release_segments(segments).map(|segment| ChunkStep {
            update: Some(TranscriptUpdate::Finalized(segment)),
            transcript: None,
        }))
    }

    /// Delivers whatever was never confirmed by a second decode, plus the
    /// final transcript. Reading the decode in force means a last decode
    /// that returned empty still delivers the tail from the last good one.
    fn finish_after(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        committed: Option<TranscriptSegment>,
        measured: Option<(&Loudness, BufferPause)>,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        let mut segments: Vec<TranscriptSegment> = committed.into_iter().collect();
        segments.extend(self.drain_closing(recording, ordinals, measured, None, cancel, decode)?);
        if !self.buffer.agreement.doubt.is_none() {
            return self.finish_in_doubt(segments);
        }
        // Nobody spoke, which is an ordinary end to a streaming transcription, not a
        // failure. `Operation::finish` still answers `NoSpeech` for callers
        // that asked for a transcript and got none.
        let words = std::mem::take(&mut self.transcript).join(" ");
        let transcript = (!words.is_empty())
            .then(|| Transcript::new(words))
            .transpose()?;
        self.finished = true;
        Ok(Some(ChunkStep {
            update: self
                .release_segments(segments)
                .map(TranscriptUpdate::Finalized),
            transcript,
        }))
    }

    fn drain_closing(
        &mut self,
        recording: &RecordingReader,
        ordinals: &mut Ordinals,
        measured: Option<(&Loudness, BufferPause)>,
        bound: Option<u64>,
        cancel: &CancelToken,
        decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Vec<TranscriptSegment>, TranscriptionError> {
        if self.buffer.agreement.doubt.withheld_from().is_some() {
            let tail = self.buffer.agreement.take_tail(bound);
            return Ok(self.commit(ordinals, tail).into_iter().collect());
        }
        let end = bound.map_or(self.decoded_end, |at| self.decoded_end.min(at));
        let owned_loudness;
        let (loudness, pause) = match measured {
            Some(measured) => measured,
            None => {
                owned_loudness = Loudness::of_with_peak(
                    recording.span(self.buffer.start()..end),
                    &mut self.press_peak,
                );
                let pause = self.buffer.pause(&owned_loudness);
                (&owned_loudness, pause)
            }
        };
        let skipped = (!matches!(pause, BufferPause::Unbroken))
            .then(|| self.skipped_speech_at_end(loudness))
            .flatten();
        let Some(skipped) = skipped else {
            let tail = if self.untimed
                && self.buffer.last_window.is_some_and(|w| w.silence > 0)
                && matches!(
                    self.buffer.agreement.waiting_words,
                    WaitingWords::SaidAgain(_)
                ) {
                self.buffer.agreement.take_end(end)
            } else {
                self.buffer.agreement.take_tail(bound)
            };
            return Ok(self.commit(ordinals, tail).into_iter().collect());
        };
        let mut segments = Vec::new();
        let old_start = self.buffer.start();
        let before = self.buffer.agreement.take_tail(Some(skipped));
        if let Some(before) = self.commit(ordinals, before) {
            segments.push(before);
        }
        let boundary = self.buffer.agreement.closing_boundary();
        let after_range = self.buffer.agreement.tail_range(bound);
        let after_words = self.buffer.agreement.candidate.words[after_range].to_vec();
        let floor = self
            .buffer
            .agreement
            .delivered
            .through()
            .max(self.buffer.agreement.doubt.read_through())
            .unwrap_or(old_start)
            .max(old_start);
        let frames = FrameGrid::new(old_start);
        let mut scan_from = frames.past(floor);
        if self.buffer.agreement.delivered.through().is_some() && floor > old_start {
            let fade_limit = (scan_from + HEARD_MARGIN_FRAMES).min(frames.index(skipped));
            while scan_from < fade_limit && loudness.is_speech(scan_from) {
                scan_from += 1;
            }
        }
        let cut_floor = frames.start(scan_from).max(floor);
        let scan_end = frames.index(skipped).min(loudness.frames());
        let onset = (scan_from..scan_end)
            .find(|&frame| loudness.is_speech(frame))
            .map_or(skipped, |frame| frames.start(frame));
        let cut = onset.saturating_sub(window::LEAD_IN_SAMPLES).max(cut_floor);
        let window = DecodedWindow {
            from: cut,
            to: end,
            silence: self.opening.closing_pad(),
        };
        let combined = if self.buffer.last_window != Some(window) && cut < end {
            let words = self.decode_window(recording, window, cancel, decode)?.words;
            let words = if crammed(&words) { Vec::new() } else { words };
            let reheard = strip_delivered_overlap(&self.buffer.agreement.delivered, words);
            splice_reheard(reheard, after_words)
        } else {
            after_words
        };
        let tail = self.buffer.agreement.deliver_words(&combined, boundary);
        if let Some(tail) = self.commit(ordinals, tail) {
            segments.push(tail);
        }
        if let Some(remaining) = skipped::unheard_speech(loudness, frames, &combined, skipped, None)
        {
            tracing::warn!(
                skipped_ms = canonical_duration(remaining.start - old_start).as_millis(),
                gap_ms = canonical_duration(remaining.end - remaining.start).as_millis(),
                "final decode still skipped speech"
            );
        }
        Ok(segments)
    }
}

#[derive(Default)]
struct Confirmation {
    // Each prefix starts at the first waiting word. Releasing words shortens every prefix.
    prefixes: Box<[usize]>,
}

impl Confirmation {
    fn new(predictions: u8) -> Self {
        Self {
            prefixes: vec![0; usize::from(predictions - 2)].into_boxed_slice(),
        }
    }

    fn observe(&mut self, mut shared: usize) -> usize {
        for prefix in &mut self.prefixes {
            let earlier = *prefix;
            *prefix = shared;
            shared = shared.min(earlier);
        }
        shared
    }

    fn released(&mut self, words: usize) {
        for prefix in &mut self.prefixes {
            // A forced cut can release more words than the decodes shared.
            *prefix = prefix.saturating_sub(words);
        }
    }
}

/// Each decode is lined up by text with the delivered words its audio
/// covers, and what follows them is new. Timings place cuts, and decide
/// only what text leaves open.
#[derive(Default)]
struct Agreement {
    confirmation: Confirmation,
    /// The latest hypothesis, including retained speech.
    candidate: Decoded,
    /// Opening words of `candidate` excluded from delivery: delivered,
    /// repeated, or skipped by timing. Later words wait for confirmation.
    words_out: usize,
    /// Sticky once a decode is placed by timing alone. Words before
    /// `words_out` are then not known to repeat delivered text, so later
    /// decodes must anchor at the last delivered word or delivered audio.
    timing_recovery: bool,
    /// The cut already excluded delivered words. Checking again can drop
    /// a genuine repeat.
    kept_waiting: bool,
    delivered: Delivered,
    /// Stream position the buffer opens at.
    start: u64,
    /// Set at a cut. The buffer's first delivery takes it, and an untimed
    /// lookback decode drops it.
    lookback: Option<Lookback>,
    /// The last decode ignored for dropping words the one in force heard.
    dropped: Option<Vec<Word>>,
    /// The last decode opened past waiting words that lie before it.
    opened_late: bool,
    /// Ready waiting words held back as an open or split number phrase.
    agreed_waiting: usize,
    /// What the last decode made of the words waiting.
    waiting_words: WaitingWords,
    doubt: Doubt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecodeWindow {
    Stride,
    ClosingPad,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DroppedMatch {
    Exact,
    Extended(usize),
}

/// What the last decode made of the words waiting.
#[derive(Default)]
enum WaitingWords {
    /// It became the decode in force.
    #[default]
    Heard,
    Empty,
    /// It was ignored, and said this many of them again, from the first.
    SaidAgain(usize),
}

enum Placement {
    /// Placed by text, or at buffer start before any delivery. Under timing
    /// recovery, delivered audio can advance `first_new`.
    ByText {
        first_new: usize,
        retiming: Option<Retiming>,
    },
    ByTiming(usize),
}

struct UntimedLookback;

#[derive(Default)]
struct Decoded {
    words: Vec<Word>,
    provisional_from: Option<usize>,
}

impl Decoded {
    fn new(words: Vec<Word>, provisional_from: Option<usize>) -> Self {
        let provisional_from = provisional_from.filter(|&from| from < words.len());
        Self {
            words,
            provisional_from,
        }
    }

    fn words(&self) -> &[Word] {
        &self.words
    }

    fn replace_split(
        &mut self,
        index: usize,
        delivered_prefix: usize,
        prefix: impl IntoIterator<Item = Word>,
        tail: Word,
    ) {
        let before = self.words.len();
        self.words[index] = tail;
        self.words.splice(index..index, prefix);
        let inserted = self.words.len() - before;
        if let Some(from) = &mut self.provisional_from {
            if *from > index {
                *from += inserted;
            } else if *from == index {
                *from = index + delivered_prefix;
            }
        }
    }

    fn prepend(&mut self, previous: &Self, count: usize) {
        self.words
            .splice(..0, previous.words[..count].iter().cloned());
        self.provisional_from = previous
            .provisional_from
            .filter(|&from| from < count)
            .or_else(|| self.provisional_from.map(|from| from + count));
    }

    fn truncate(&mut self, count: usize) {
        self.words.truncate(count);
        self.provisional_from = self.provisional_from.filter(|&from| from < count);
    }

    fn drain_prefix(&mut self, count: usize) {
        self.words.drain(..count);
        self.provisional_from = self
            .provisional_from
            .map(|from| from.saturating_sub(count))
            .filter(|&from| from < self.words.len());
    }
}

struct Prepared {
    decoded: Decoded,
    /// How many opening words come from the decode before.
    restored: usize,
    /// How many waiting words it opens past, with none of them restored.
    missed: usize,
}

impl Agreement {
    fn next_buffer(&mut self, start: u64, lookback: u64) -> Self {
        Self {
            start,
            confirmation: std::mem::take(&mut self.confirmation),
            lookback: Some(Lookback {
                from: lookback,
                boundary_at_cut: None,
            }),
            delivered: std::mem::take(&mut self.delivered).carry_past(lookback),
            doubt: std::mem::take(&mut self.doubt),
            ..Self::default()
        }
    }

    /// [`Self::next_buffer`], also keeping the waiting words, which lie
    /// past the cut. A decode that opens with them confirms them rather
    /// than hearing them afresh.
    fn next_buffer_keeping_waiting(&mut self, start: u64, lookback: u64) -> Self {
        let mut waiting = std::mem::take(&mut self.candidate);
        let kept_waiting = !self.timing_recovery && self.words_out > 0;
        waiting.drain_prefix(std::mem::take(&mut self.words_out));
        Self {
            kept_waiting,
            candidate: waiting,
            agreed_waiting: std::mem::take(&mut self.agreed_waiting),
            waiting_words: std::mem::take(&mut self.waiting_words),
            ..self.next_buffer(start, lookback)
        }
    }

    fn lookback_from(&self) -> Option<u64> {
        self.lookback.as_ref().map(|cut| cut.from)
    }

    /// Strips pre-cut words from a lookback decode and records the boundary
    /// at the cut. Any untimed word clears `self.lookback` and returns
    /// `Err(UntimedLookback)`.
    fn split_lookback(
        &mut self,
        mut decoded: Decoded,
        window: LookbackWindow,
        closing: bool,
    ) -> Result<Decoded, UntimedLookback> {
        if decoded.words().iter().any(|word| word.span.is_none()) {
            self.lookback = None;
            return Err(UntimedLookback);
        }
        // Split before alignment, or the lookback can discard new words with
        // the delivered ones they are joined to.
        self.doubt.answer(decoded.words());
        self.split_joined(&mut decoded);
        self.split_at_boundary(&mut decoded);
        let again = self.delivered_again(decoded.words(), Some(window));
        if let Some(again) = &again {
            self.split_compound(&mut decoded, again.words);
        }
        // Read before retiming, which can move the last word onto one piece of it.
        let pieces = self.pieces_through(decoded.words());
        if let Some(again) = &again {
            // Stripping a repeat that covers the waiting words would make
            // a correction look like silence.
            if closing
                && again.words == decoded.words().len()
                && !self.waiting().is_empty()
                && self.ends_with_last_delivered(decoded.words())
                && let Some(span) = decoded.words().last().and_then(|word| word.span.as_ref())
                && self.waiting().iter().all(|word| {
                    word.span
                        .as_ref()
                        .is_some_and(|tail| span.start <= tail.start && tail.end <= span.end)
                })
            {
                self.candidate.truncate(self.words_out);
                self.agreed_waiting = 0;
            }
            self.delivered.retime(&again.retiming, decoded.words());
        }
        let by_text = again.map(|again| again.words);
        let buffer_words = by_text.unwrap_or_else(|| self.first_word_at_cut(decoded.words()));
        let buffer_words = buffer_words.max(pieces);
        tracing::debug!(
            by_text = by_text.is_some(),
            before = buffer_words,
            "lookback split"
        );
        if let Some(lookback) = &mut self.lookback {
            // The word before the cut went out in an earlier decode, so a
            // mark written on it here is not known to be on that word.
            lookback.boundary_at_cut =
                delivered::boundary_at(decoded.words(), buffer_words).map(HeardBoundary::unmarked);
        }
        decoded.drain_prefix(buffer_words);
        Ok(decoded)
    }

    /// Where the opening words end that lie over the last delivered word, when
    /// that has a digit or a symbol. This decode can hear one in pieces, maybe
    /// from the middle, so its text can't show that it went out.
    fn pieces_through(&self, words: &[Word]) -> usize {
        let last = self.delivered.words().last();
        let Some(last) = last.filter(|last| last.holds_digit_or_symbol()) else {
            return 0;
        };
        let (typed_from, typed_through) = last
            .span
            .as_ref()
            .map_or((0, 0), |span| (span.start, span.end));
        let waiting = self.waiting().first().and_then(|word| word.span.as_ref());
        // A waiting word can only bring this closer: it never went out.
        let until = |end: u64| waiting.map_or(end, |waiting| end.min(waiting.start));
        let through = until(self.start.max(typed_through));
        let is_piece = |word: &Word| {
            let Some(span) = &word.span else {
                return false;
            };
            // A joined word can go on into speech that never went out.
            let reach = if word.holds_digit_or_symbol() {
                span.end.saturating_sub(Word::DRIFT)
            } else {
                u64::midpoint(span.start, span.end)
            };
            reach < through && !word.lies_apart_from(last)
        };
        let is_over = |word: &Word| {
            let span = word.span.as_ref();
            span.is_some_and(|span| u64::midpoint(span.start, span.end) >= typed_from)
        };
        let Some(first) = words.iter().position(is_over) else {
            return 0;
        };
        // "422" over a typed "4" says more than went out.
        let content = doubt::content_of([last]);
        let by_audio = (first..words.len())
            .rev()
            .find(|&at| {
                is_piece(&words[at]) && content.holds(&doubt::content_of(&words[first..=at]))
            })
            .map_or(0, |last_piece| last_piece + 1);
        // Timings drift, so the end of it can also be heard just past it.
        let starts_before = |word: &Word, end: u64| {
            let span = word.span.as_ref();
            span.is_some_and(|span| span.start < end)
        };
        let sure = words[first..]
            .iter()
            .take_while(|word| starts_before(word, through))
            .count();
        let limit = until(through + Word::DRIFT);
        let by_text = if sure > 0 {
            let run: Vec<_> = words[first..]
                .iter()
                .take_while(|word| starts_before(word, limit))
                .map(|word| SpokenParts::of(&word.text))
                .collect();
            SpokenParts::of(&last.text).end_said_in(&run, sure)
        } else {
            0
        };
        by_audio.max(if by_text > 0 { first + by_text } else { 0 })
    }

    fn first_word_at_cut(&self, words: &[Word]) -> usize {
        words
            .iter()
            .position(|word| {
                word.span
                    .as_ref()
                    .is_some_and(|span| span.start >= self.start)
            })
            .unwrap_or(words.len())
    }

    /// The opening words of a decode that say delivered words again, by
    /// text and order. Two decodes time one word up to a second apart, so
    /// timing can't tell a delivered word from a new one.
    ///
    /// A lookback decode opens at `lookback` and says every delivered word
    /// from there on, the first maybe clipped. A buffer decode says the
    /// buffer's own delivered words, after the carried ones whose audio
    /// runs past the cut.
    ///
    /// `None` when the opening differs in more than `TOLERATED_LOSS` words
    /// and keeps fewer than half of the last `CARRIED_WORDS`.
    fn delivered_again(&self, words: &[Word], lookback: Option<LookbackWindow>) -> Option<Again> {
        let expected = match lookback {
            Some(LookbackWindow { from, .. }) => self.delivered.since_lookback(from),
            None => self.delivered.past_cut(self.start),
        };
        if expected.words.is_empty() {
            return None;
        }
        let cut = lookback.map(|_| self.start);
        let opening =
            Opening::delivered(expected.words, expected.clipped, self.waiting(), words, cut);
        if let Some(window) = lookback
            && let Some(span) = opening
                .first_said
                .and_then(|said| words[said].span.as_ref())
            && span.start >= self.start
        {
            // A match wholly inside the opening silence cannot be a new utterance.
            // A forced cut can land in speech, so only the waiting text can settle it.
            let old = match window.pause_end {
                Some(end) => span.start < end && span.end <= end,
                None => {
                    let by_timing = self.first_word_at_cut(words);
                    opening.unlike_next[opening.words] < opening.unlike_next[by_timing]
                }
            };
            if !old {
                return None;
            }
        }
        let recent = expected.words.len().saturating_sub(CARRIED_WORDS);
        let kept = opening
            .pairs
            .iter()
            .filter(|&&(was, said)| {
                was >= recent && lcp(&expected.words[was..], &words[said..]) > 0
            })
            .count();
        (opening.revised <= TOLERATED_LOSS || 2 * kept >= CARRIED_WORDS).then(|| Again {
            words: opening.words,
            retiming: expected.retiming(&opening),
        })
    }

    fn waiting(&self) -> &[Word] {
        &self.candidate.words[self.words_out..]
    }

    fn undelivered_timed(&self) -> Option<&[Word]> {
        self.candidate
            .words
            .iter()
            .all(|word| word.span.is_some())
            .then(|| &self.candidate.words[self.tail_range(None).start..])
    }

    /// Words past skipped speech wait so delivery leaves no hole behind.
    /// Agreed words inside a split number phrase also wait until the phrase
    /// closes or a pause ends it.
    fn agree_in(
        &mut self,
        current: Decoded,
        decode_window: DecodeWindow,
        trailing_pause: impl FnOnce(&Word) -> bool,
        find_skipped: impl FnOnce(Option<u64>, &[Word]) -> Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        let empty = current.words().is_empty();
        let waiting = self.waiting();
        let mut said_again = (0..current.words().len())
            .map(|at| lcp(waiting, &current.words()[at..]))
            .max()
            .unwrap_or(0);
        let (confirmed, standing) = self.take_decode(
            current,
            decode_window,
            &mut said_again,
            trailing_pause,
            find_skipped,
        );
        self.waiting_words = match standing {
            Standing::Ignored if empty => WaitingWords::Empty,
            Standing::Ignored => WaitingWords::SaidAgain(said_again),
            Standing::Current | Standing::PastSkipped(_) | Standing::Settled => WaitingWords::Heard,
        };
        (confirmed, standing)
    }

    /// Tells what `decoded` says past the typed text from what it says again.
    fn split_at_boundary(&mut self, decoded: &mut Decoded) {
        if let Some((reading, typed, rest)) = decode::split_straddling(decoded, self) {
            let delivered = self.delivered.words();
            let typed = &delivered[delivered.len() - typed..];
            self.doubt.contradict(&reading, typed, rest);
            self.doubt.drop_typed(delivered);
        }
    }

    fn check_resolved(&self) -> Result<(), TranscriptionError> {
        if self.doubt.is_none() {
            return Ok(());
        }
        let review = self.doubt.review(self.waiting());
        Err(match self.doubt.withheld_from() {
            Some(_) => TranscriptionError::incomplete(review),
            None => TranscriptionError::incomplete_at_end(review),
        })
    }

    /// Where the waiting words start that a doubt holds back.
    fn withheld_from(&self) -> Option<u64> {
        let from = self.doubt.withheld_from()?;
        let first = self.waiting().first().and_then(|word| word.span.as_ref());
        Some(first.map_or(from, |first| first.start.min(from)))
    }

    #[cfg(test)]
    fn agree(
        &mut self,
        current: Vec<Word>,
        skipped: Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        self.agree_decoded(Decoded::new(current, None), skipped)
    }

    #[cfg(test)]
    fn agree_decoded(
        &mut self,
        current: Decoded,
        skipped: Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        self.agree_in(current, DecodeWindow::Stride, |_| true, |_, _| skipped)
    }

    fn confirms_dropped(&self, said: &[Word], shared: usize) -> Option<DroppedMatch> {
        let last = self.dropped.as_deref()?;
        let agreed = lcp(last, said);
        if last.len() == said.len() && agreed == said.len() {
            return Some(DroppedMatch::Exact);
        }
        (agreed > shared && reaches_end(self.waiting(), said))
            .then_some(DroppedMatch::Extended(agreed))
    }

    fn take_decode(
        &mut self,
        current: Decoded,
        decode_window: DecodeWindow,
        said_again: &mut usize,
        trailing_pause: impl FnOnce(&Word) -> bool,
        find_skipped: impl FnOnce(Option<u64>, &[Word]) -> Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        let Some(Prepared {
            decoded: mut current,
            restored,
            missed,
        }) = self.prepare(current)
        else {
            return (None, Standing::Ignored);
        };
        let Some(placement) = self.placement(current.words()) else {
            return (None, Standing::Ignored);
        };
        let (first_new, prefix_confirmed) = match &placement {
            Placement::ByText {
                first_new,
                retiming,
            } => {
                self.split_compound(&mut current, *first_new);
                (*first_new, retiming.as_ref().is_some_and(|r| r.confirmed))
            }
            Placement::ByTiming(first_new) => (*first_new, false),
        };
        let words = current.words();
        let said = &words[first_new..];
        let shared = lcp(self.waiting(), said);
        *said_again = shared;
        let opening = (shared < self.waiting().len()).then(|| {
            Opening::waiting(
                self.candidate.words(),
                self.words_out,
                words,
                first_new,
                self.delivered.through(),
            )
        });
        let partial = opening.as_ref().map_or_else(Vec::new, |opening| {
            opening.partial_spellings(self.waiting(), said)
        });
        let preserved = if self.agreed_waiting == 0 {
            Some(0)
        } else if shared >= self.agreed_waiting {
            Some(self.agreed_waiting)
        } else {
            preserves_agreed(&self.waiting()[..self.agreed_waiting], said)
        };
        let breaks_agreed = preserved.is_none();
        if breaks_agreed && self.doubt.withholds() {
            self.dropped = None;
            return (None, Standing::Ignored);
        }
        // A decode that ends inside an agreed number says nothing in its place.
        let repeated = self
            .confirms_dropped(said, shared)
            .filter(|_| !breaks_agreed || shared < said.len());
        let waiting = &self.candidate.words[self.words_out..];
        let mut replaced = None;
        let mut is_ignored = false;
        if repeated.is_none()
            && (!partial.is_empty()
                || breaks_agreed
                || self.dropped_window(words, first_new, decode_window, opening.as_ref()))
        {
            // An omission elsewhere cannot undo a correction on this word's audio.
            replaced = waiting
                .get(shared)
                .zip(said.get(shared))
                .filter(|(old, new)| {
                    (first_new == 0 || prefix_confirmed)
                        && shared >= self.agreed_waiting
                        && old.covers(new)
                        && new.covers(old)
                        && !waiting[shared + 1..].iter().any(|other| new.covers(other))
                        && !said[shared + 1..].iter().any(|other| old.covers(other))
                        && !old.says_same(new)
                });
            is_ignored = replaced.is_none();
        }
        // An ignored decode proves nothing, not even that a word came back.
        if !is_ignored {
            self.doubt.settle(&words[first_new.max(restored)..]);
        }
        for &row in &partial {
            self.doubt.lose(&waiting[row..=row], SettledBy::Spelling);
        }
        if is_ignored {
            self.dropped = Some(said.to_vec());
            return (None, Standing::Ignored);
        }
        if let Some((old, _)) = replaced {
            self.doubt.lose(std::slice::from_ref(old), SettledBy::Audio);
            // A correction doesn't excuse a word left out beside it.
            for (other, settled_by) in left_out(&waiting[shared + 1..], &said[shared + 1..]) {
                self.doubt.lose(other, settled_by);
            }
        }
        let agreed = &waiting[..self.agreed_waiting];
        if breaks_agreed && !doubt::says_as_much(said, agreed) {
            self.doubt.lose(agreed, SettledBy::Spelling);
        }
        for missed in waiting[..missed].chunks(1) {
            self.doubt.lose(missed, SettledBy::Audio);
        }
        // A discarded reading may break agreement, never supply a new word boundary.
        let interrupted = self.dropped.take().is_some()
            && repeated.is_none()
            && matches!(self.waiting_words, WaitingWords::SaidAgain(count) if count < shared);
        let by_text = match placement {
            Placement::ByText { retiming, .. } => {
                if let Some(retiming) = &retiming {
                    self.delivered.retime(retiming, words);
                } else if let Some(last) = words[..first_new].last() {
                    self.delivered.retime_last(last);
                }
                true
            }
            Placement::ByTiming(_) => {
                self.timing_recovery = true;
                false
            }
        };
        let skipped = if words.iter().all(|word| word.span.is_some()) {
            find_skipped(self.delivered.through(), said)
        } else {
            None
        };
        let shared = if restored > 0 || interrupted {
            0
        } else if repeated == Some(DroppedMatch::Exact)
            && shared == 0
            && self.delivered.words().is_empty()
        {
            // The new opening matches the discarded reading, not the candidate.
            said.len()
        } else if let Some(DroppedMatch::Extended(agreed)) = repeated
            && by_text
            && first_new > 0
            && words.iter().all(|word| word.span.is_some())
        {
            agreed
        } else {
            shared
        };
        let matched = first_new + shared;
        let agreed = first_new + self.confirmation.observe(shared);
        let before_skipped = match skipped {
            Some(at) => first_new + heard_before(&words[first_new..matched], at),
            None => matched,
        };
        let before_provisional = current
            .provisional_from
            .map_or(agreed, |from| from.clamp(first_new, agreed));
        let before_doubt = self
            .doubt
            .withheld_from()
            .map_or(agreed, |from| first_new + known_before(said, from));
        let ready = agreed
            .min(before_skipped)
            .min(before_provisional)
            .min(before_doubt);
        let mut deliverable = before_split_number(words, first_new, ready);
        if deliverable == words.len()
            && deliverable > first_new
            && let Some(phrase) = before_open_number(words, first_new)
            && !trailing_pause(&words[words.len() - 1])
        {
            deliverable = phrase;
        }
        // A decode placed by timing alone has not agreed with anything yet.
        let settled = by_text
            && agreed == words.len()
            && (repeated.is_some() || words.len() == self.candidate.words.len())
            && skipped.is_none()
            && deliverable == agreed;
        self.candidate = current;
        self.words_out = first_new;
        self.kept_waiting = false;
        let confirmed = self.deliver(first_new..deliverable);
        let carried_agreed = preserved
            .unwrap_or(0)
            .saturating_sub(deliverable - first_new);
        self.agreed_waiting = ready.saturating_sub(deliverable).max(carried_agreed);
        let standing = match skipped {
            _ if settled => Standing::Settled,
            Some(skipped) if matched > before_skipped => Standing::PastSkipped(skipped),
            _ => Standing::Current,
        };
        (confirmed, standing)
    }

    fn prepare(&mut self, mut decode: Decoded) -> Option<Prepared> {
        // Leave the last good decode in force so an empty decode does not
        // stall later steps.
        if decode.words().is_empty() {
            return None;
        }
        // Lookback already split the boundary before discarding delivered words.
        let holds_boundary = self.lookback.is_none();
        if holds_boundary {
            self.doubt.answer(decode.words());
        }
        self.split_joined(&mut decode);
        if holds_boundary {
            self.split_at_boundary(&mut decode);
        }
        let opens_late = self.missing_prefix_len(decode.words());
        // A decode that opens late once may have missed the opening. Two in a
        // row can't hold back what both of them say, unless that has to wait.
        let restored = opens_late.filter(|_| !self.opened_late || self.doubt.withholds());
        self.opened_late = opens_late.is_some();
        if let Some(count) = restored {
            decode.prepend(&self.candidate, count);
        }
        Some(Prepared {
            decoded: decode,
            restored: restored.unwrap_or(0),
            missed: opens_late
                .filter(|_| restored.is_none())
                .map_or(0, |count| count - self.words_out),
        })
    }

    fn split_joined(&self, decode: &mut Decoded) {
        let (delivered, waiting) = (self.delivered.words(), self.waiting());
        decode::split_spelled_letters(decode, delivered, waiting);
        if !delivered.is_empty() {
            decode::split_merged(decode, delivered, waiting, self.start);
        }
    }

    fn missing_prefix_len(&self, current: &[Word]) -> Option<usize> {
        let anchor = current.get(..RESTORE_ANCHOR_WORDS)?;
        let opening = anchor[0].span.as_ref()?;
        let candidate = self.candidate.words();
        for offset in self.words_out + RESTORE_MIN_MISSING_WORDS..candidate.len() {
            let Some(previous) = candidate.get(offset..offset + RESTORE_ANCHOR_WORDS) else {
                break;
            };
            if lcp(previous, anchor) != RESTORE_ANCHOR_WORDS {
                continue;
            }
            let same_audio = previous.iter().zip(anchor).all(|(old, new)| {
                old.span
                    .as_ref()
                    .zip(new.span.as_ref())
                    .is_some_and(|(old, new)| {
                        old.start.abs_diff(new.start) <= RESTORE_TIMING_TOLERANCE_SAMPLES
                    })
            });
            let uncovered = candidate[self.words_out..offset].iter().all(|word| {
                word.span
                    .as_ref()
                    .is_some_and(|span| span.end <= opening.start + RESTORE_MARGIN_SAMPLES)
            });
            if same_audio && uncovered {
                return Some(offset);
            }
        }
        None
    }

    fn placement(&self, current: &[Word]) -> Option<Placement> {
        // Once words are out, a lone repeated word is too little to place a
        // decode by: a heavily revised decode shows one by chance.
        let least = if self.words_out > 0 { 2 } else { 1 };
        let nothing_out = self.words_out == 0 || self.delivered.own().is_empty();
        if let Some(prefix) = self.delivered_prefix(current, least)
            && (prefix.words > 0 || (nothing_out && !self.timing_recovery))
        {
            let first_new = if self.timing_recovery
                && !self.ends_with_last_delivered(&current[..prefix.words])
            {
                prefix.words.max(self.in_delivered_audio(current)?)
            } else {
                prefix.words
            };
            return Some(Placement::ByText {
                first_new,
                retiming: prefix.retiming,
            });
        }
        tracing::debug!(
            heard = self.candidate.words.len(),
            current = current.len(),
            "decode lost its place"
        );
        self.in_delivered_audio(current).map(Placement::ByTiming)
    }

    fn delivered_prefix(&self, words: &[Word], least_repeated: usize) -> Option<DeliveredPrefix> {
        if self.words_out > 0
            && let Some(again) = self.delivered_again(words, None)
            && (again.words != 1
                || !self.is_last_delivered(&words[0])
                    && self
                        .delivered
                        .last()
                        .is_some_and(|last| !words[0].lies_apart_from(last))
                || words[0]
                    .span
                    .as_ref()
                    .zip(self.delivered.through())
                    .is_none_or(|(span, through)| span.start < through))
        {
            return Some(DeliveredPrefix {
                words: again.words,
                retiming: Some(again.retiming),
            });
        }
        self.repeated(words, least_repeated)
            .map(|words| DeliveredPrefix {
                words,
                retiming: None,
            })
    }

    fn ends_with_last_delivered(&self, words: &[Word]) -> bool {
        let delivered = self.delivered.words();
        let (Some(word), Some(last)) = (words.last(), self.delivered.last()) else {
            return false;
        };
        if !word.says_same(last) {
            return false;
        }
        match (&word.span, &last.span) {
            (Some(word), Some(last)) => {
                word == last || (word.start < last.end && last.start < word.end)
            }
            _ => {
                words.len() >= 2
                    && delivered.len() >= 2
                    && lcp(&delivered[delivered.len() - 2..], &words[words.len() - 2..]) == 2
            }
        }
    }

    fn in_delivered_audio(&self, words: &[Word]) -> Option<usize> {
        let through = self.delivered.through()?;
        let margin = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;
        let mut start = 0;
        for (index, word) in words.iter().enumerate() {
            let span = word.span.as_ref()?;
            if span.start + margin < through {
                start = index + 1;
            }
        }
        if let Some(word) = words.get(start)
            && self.is_last_delivered(word)
        {
            // Rewriting the prefix can shift the last word in time.
            // A later timestamp alone doesn't prove the speaker repeated it.
            let separate = match words[..start].last() {
                Some(before) => {
                    self.is_last_delivered(before)
                        || SpokenParts::of(&before.text).ends_in(&SpokenParts::of(&word.text))
                        || before.repeats_number(self.delivered.words())
                }
                None => {
                    self.start >= through
                        || self
                            .waiting()
                            .first()
                            .is_some_and(|old| old.says_same(word) && old.shares_audio(word))
                }
            };
            if !separate {
                start += 1;
            }
        }
        Some(start)
    }

    /// How many opening words of `words` were delivered already. It finds
    /// the longest, latest run of the last delivered words in the opening,
    /// of at least `least` words. Every delivered word after the run counts
    /// as said too, however the decode words it now. Zero when no run turns
    /// up, since the decode opened past them. `None` when the decode ends
    /// before the delivered words do.
    fn repeated(&self, words: &[Word], least: usize) -> Option<usize> {
        let delivered = self.delivered.words();
        let carried = &delivered[delivered.len().saturating_sub(CARRIED_WORDS)..];
        for count in (least..=carried.len().min(words.len())).rev() {
            for at in (0..=carried.len() - count).rev() {
                let (run, rest) = carried[at..].split_at(count);
                for end in self.opening_runs(run, words) {
                    let through = end + said_through(rest, &words[end..])?;
                    if self.words_out == 0 || self.opens_new_audio(words, through) {
                        return Some(through);
                    }
                }
            }
        }
        Some(0)
    }

    /// Where `run` appears at the opening of `words`, as the index past
    /// it. Speech repeats itself, so a run is trusted only where a cut
    /// leaves what is heard again: at the very opening, after at most a
    /// fragment or a junk word, and starting before the delivered end —
    /// where new speech cannot be — when it is timed. A timed single word
    /// must also be the last delivered word, or end before the delivered
    /// end.
    ///
    /// Once words are out, a full carried run may sit anywhere in the
    /// decode. Before then, a decode repeats only a fragment at its
    /// opening.
    fn opening_runs<'a>(
        &'a self,
        run: &'a [Word],
        words: &'a [Word],
    ) -> impl Iterator<Item = usize> + 'a {
        let count = run.len();
        let reach = if count >= CARRIED_WORDS && self.words_out > 0 {
            words.len()
        } else {
            count + REPEAT_REACH
        };
        let before_delivered_end = move |word: &Word, edge: fn(&std::ops::Range<u64>) -> u64| match (
            &word.span,
            self.delivered.through(),
        ) {
            (Some(span), Some(through)) => edge(span) < through,
            (None, _) => true,
            _ => false,
        };
        (count..=reach.min(words.len())).filter(move |&end| {
            let first = &words[end - count];
            let last = &words[end - 1];
            lcp(run, &words[end - count..]) == count
                && before_delivered_end(first, |span| span.start)
                && (count > 1
                    || self.is_last_delivered(last)
                    || before_delivered_end(last, |span| span.end))
        })
    }

    fn is_last_delivered(&self, word: &Word) -> bool {
        self.delivered
            .last()
            .is_some_and(|last| last.says_same(word))
    }

    /// Whether the word at `end` starts past the delivered audio, within
    /// `HEARD_MARGIN_FRAMES`. True when there is no such word or no timing
    /// to compare.
    fn opens_new_audio(&self, words: &[Word], end: usize) -> bool {
        let margin = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;
        match (
            words.get(end).and_then(|word| word.span.as_ref()),
            self.delivered.through(),
        ) {
            (Some(span), Some(through)) => span.start + margin >= through,
            _ => true,
        }
    }

    fn dropped_window(
        &self,
        current: &[Word],
        first_new: usize,
        decode_window: DecodeWindow,
        opening: Option<&Opening>,
    ) -> bool {
        let candidate = self.candidate.words();
        let waiting = self.waiting();
        let said = &current[first_new..];
        if candidate.is_empty() {
            return false;
        }
        if waiting.is_empty() {
            if said.is_empty()
                || current[..first_new]
                    .last()
                    .is_some_and(|word| self.is_last_delivered(word))
                || self
                    .delivered
                    .through()
                    .zip(said.last().and_then(|word| word.span.as_ref()))
                    .is_some_and(|(through, last)| last.end > through)
            {
                return false;
            }
            return Opening::of(candidate, false, &[], current, None).missing != 0;
        }
        let Some(opening) = opening else {
            return false;
        };
        if decode_window == DecodeWindow::ClosingPad
            && waiting.len().saturating_sub(said.len()) <= TOLERATED_LOSS
            && (lcp(waiting, said) == said.len()
                || (!said.is_empty() && reaches_end(waiting, said)))
        {
            return false;
        }
        if let Some(from) = self.candidate.provisional_from {
            let (established, provisional) = candidate.split_at(from.max(self.words_out));
            let prefix = Opening::of(established, false, &[], current, None);
            let replacement = &current[prefix.words..];
            // Ending early isn't a revision, even when the missing words were provisional.
            if prefix.missing == 0
                && lcp(provisional, replacement) < replacement.len()
                && replacement
                    .iter()
                    .any(|word| Word::runs_match_audio(provisional, std::slice::from_ref(word)))
            {
                return false;
            }
        }
        let through = self.delivered.through();
        let mut missing = opening.missing;
        if missing != 0 && self.delivered.words().is_empty() {
            let covers = waiting
                .iter()
                .all(|old| said.iter().any(|new| new.covers(old)));
            if covers || decode::revises_spelling(waiting, said) {
                return false;
            }
        }
        if missing != 0
            && let Some(last) = waiting.last()
        {
            // An unfinished token ("example dot") can be a prefix of the
            // new word ("example.com"), even though no whole words match.
            for (index, joined) in said.iter().enumerate().filter(|(_, word)| {
                word.covers(last) || (word.span.is_none() && last.span.is_none())
            }) {
                let untimed_join = joined.span.is_none() && last.span.is_none();
                let max_tail = joined.trailing_touched(waiting);
                if let Some(from) = (1..=max_tail).rev().find_map(|len| {
                    let from = waiting.len() - len;
                    let tail = &waiting[from..];
                    let parts: Vec<_> = tail
                        .iter()
                        .map(|word| SpokenParts::of(&word.text))
                        .collect();
                    let matches_number = if untimed_join {
                        let texts: Vec<&str> = tail.iter().map(|word| word.text.as_str()).collect();
                        is_number_prefix(&texts, &joined.text)
                    } else {
                        WrittenNumber::parse(&joined.text).is_some()
                            && trailing_number_start(tail.len(), |i| tail[i].text.as_str())
                                == Some(0)
                    };
                    let matches_prefix = SpokenParts::of(&joined.text).rest_after(&parts).is_some()
                        || super::layer::remaining_digits(
                            &joined.text,
                            tail.iter().map(|word| word.text.as_str()),
                        )
                        .is_some()
                        || matches_number;
                    (matches_prefix && Word::runs_match_audio(tail, std::slice::from_ref(joined)))
                        .then_some(from)
                }) {
                    missing = Opening::waiting(
                        &candidate[..self.words_out + from],
                        self.words_out,
                        &current[..first_new + index],
                        first_new,
                        through,
                    )
                    .missing;
                    break;
                }
            }
        }
        // A later word can absorb earlier speech. A longer first word
        // doesn't confirm a missing suffix.
        missing != 0
            && !waiting.iter().enumerate().all(|(at, old)| {
                let Some(was) = &old.span else {
                    return false;
                };
                if was.is_empty() {
                    return said.iter().any(|new| new.covers(old));
                }
                opening.pairs.iter().any(|&(before, now)| {
                    at <= before
                        && said[now]
                            .span
                            .as_ref()
                            .is_some_and(|span| span.start <= was.start && was.end <= span.end)
                        && said[now].says_same(&waiting[before])
                })
            })
    }

    fn deliver(&mut self, range: std::ops::Range<usize>) -> Option<TranscriptSegment> {
        let released = range.end - self.words_out;
        self.confirmation.released(released);
        self.agreed_waiting = self.agreed_waiting.saturating_sub(released);
        self.words_out = range.end;
        if range.is_empty() {
            return None;
        }
        let start = range.start;
        let segment = segment_of(&self.candidate.words[range.clone()])?;
        let at_cut = self.lookback.take().and_then(|cut| cut.boundary_at_cut);
        let before = self
            .delivered
            .boundary_before(&self.candidate.words, start)
            .or(at_cut)
            .unwrap_or_default();
        let delivered = &self.candidate.words[range];
        self.delivered.push(delivered, &before);
        self.doubt.pass(delivered);
        self.doubt.drop_typed(self.delivered.words());
        Some(segment.with_boundary_before(before))
    }

    fn closing_boundary(&mut self) -> HeardBoundary {
        let at_cut = self.lookback.take().and_then(|cut| cut.boundary_at_cut);
        self.delivered
            .boundary_before(&self.candidate.words, self.words_out)
            .or(at_cut)
            .unwrap_or_default()
    }

    fn deliver_words(
        &mut self,
        words: &[Word],
        before: HeardBoundary,
    ) -> Option<TranscriptSegment> {
        let segment = segment_of(words)?;
        self.delivered.push(words, &before);
        self.doubt.pass(words);
        self.doubt.drop_typed(self.delivered.words());
        self.words_out = self.candidate.words.len();
        self.agreed_waiting = 0;
        Some(segment.with_boundary_before(before))
    }

    fn has_waiting_words(&self) -> bool {
        self.doubt.withheld_from().is_some() || !self.tail_range(None).is_empty()
    }

    fn deferred_cap_cut(
        &self,
        first_decode: bool,
        loudness: &Loudness,
        skipped: Option<u64>,
    ) -> Option<(std::ops::Range<usize>, u64)> {
        let (prefix, through) = if self.delivered.own().is_empty() {
            let tail = self.tail_range(skipped);
            let start = tail.start;
            let words = &self.candidate.words[tail];
            let split = if first_decode {
                self.before_clipped_tail(words, loudness)?
            } else {
                // The latest predictions can agree before the full history does.
                let shared = *self.confirmation.prefixes.first()?;
                (self.words_out + shared).saturating_sub(start)
            };
            let split = self
                .candidate
                .provisional_from
                .map_or(split, |from| split.min(from.saturating_sub(start)));
            let end = before_split_number(words, 0, split);
            if end == 0 || end >= words.len() {
                return None;
            }
            (start..start + end, words[end - 1].span.as_ref()?.end)
        } else {
            (self.words_out..self.words_out, self.delivered.through()?)
        };
        let mut cut = skipped
            .map_or(through, |at| at.min(through))
            .saturating_sub(CUT_OVERLAP_SAMPLES);
        if let Some(word) = self.candidate.words.get(prefix.end) {
            cut = cut.min(word.span.as_ref()?.start);
        }
        (cut > self.start).then_some((prefix, cut))
    }

    fn before_clipped_tail(&self, words: &[Word], loudness: &Loudness) -> Option<usize> {
        let last = words.last()?.span.as_ref()?;
        // The decoder can turn one clipped word into several words
        // with the same timestamp.
        let past = FrameGrid::new(self.start).past(last.end);
        if (past..loudness.frames()).any(|frame| !loudness.is_speech(frame)) {
            return None;
        }
        words
            .iter()
            .rposition(|word| {
                word.span
                    .as_ref()
                    .is_some_and(|span| span.end <= last.start && span.end < last.end)
            })
            .map(|index| index + 1)
    }

    fn tail_range(&self, skipped: Option<u64>) -> std::ops::Range<usize> {
        let candidate = self.candidate.words();
        // Under timing recovery or before words go out, accept one repeated
        // word on drain without recovery checks, never moving before `words_out`.
        let undelivered = if (self.words_out > 0 || self.kept_waiting) && !self.timing_recovery {
            self.words_out
        } else {
            self.delivered_prefix(candidate, 1)
                .map_or(candidate.len(), |prefix| prefix.words)
                .max(self.words_out)
        };
        let through = match skipped {
            Some(at) => undelivered + heard_before(&candidate[undelivered..], at),
            None => candidate.len(),
        };
        let withheld = self.doubt.withheld_from().map_or(through, |from| {
            undelivered + known_before(&candidate[undelivered..], from)
        });
        undelivered..through.min(withheld)
    }

    fn preview(&self) -> String {
        self.candidate.words[self.tail_range(None)]
            .iter()
            .take_while(|word| word.inferred_from.is_none())
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn take_cap_tail(&mut self, skipped: Option<u64>) -> (Option<TranscriptSegment>, Option<u64>) {
        let mut range = self.tail_range(skipped);
        let waiting_from = self.candidate.provisional_from.and_then(|from| {
            let end = from.clamp(range.start, range.end);
            let span = self.candidate.words.get(end)?.span.as_ref()?;
            if span.start <= self.start {
                return None;
            }
            range.end = end;
            Some(span.start)
        });
        (self.deliver(range), waiting_from)
    }

    /// Delivers the words no second decode confirmed — up to `skipped`,
    /// where speech the decode missed begins, when there is such a place.
    fn take_tail(&mut self, skipped: Option<u64>) -> Option<TranscriptSegment> {
        let range = self.tail_range(skipped);
        self.deliver(range)
    }

    fn take_end(&mut self, at: u64) -> Option<TranscriptSegment> {
        match self.waiting_words {
            WaitingWords::Empty => self
                .candidate
                .truncate(self.words_out + self.agreed_waiting),
            WaitingWords::SaidAgain(count) => {
                self.candidate
                    .truncate(self.words_out + count.max(self.agreed_waiting));
            }
            WaitingWords::Heard => {}
        }
        self.take_tail(Some(at))
    }
}

fn preserves_agreed(held: &[Word], said: &[Word]) -> Option<usize> {
    if held.is_empty() {
        return Some(0);
    }
    if said.is_empty() {
        return None;
    }
    let held_parts: Vec<_> = held
        .iter()
        .map(|word| SpokenParts::of(&word.text))
        .collect();
    let said_parts: Vec<_> = said
        .iter()
        .map(|word| SpokenParts::of(&word.text))
        .collect();
    let held_spoken = std::cell::LazyCell::new(|| {
        SpokenWords::from_words(held.iter().map(|word| word.text.as_str()))
    });
    let said_spoken = std::cell::LazyCell::new(|| {
        SpokenWords::from_words(said.iter().map(|word| word.text.as_str()))
    });

    for start in 0..said.len() {
        let mut visited = vec![vec![false; said.len() + 1]; held.len() + 1];
        let mut stack = vec![(0usize, start)];
        visited[0][start] = true;
        let mut best: Option<usize> = None;
        while let Some((h, s)) = stack.pop() {
            if h == held.len() {
                best = Some(best.map_or(s, |prev| prev.min(s)));
                continue;
            }
            if s == said.len() {
                continue;
            }
            let mut push = |nh: usize, ns: usize| {
                if !visited[nh][ns] {
                    visited[nh][ns] = true;
                    stack.push((nh, ns));
                }
            };
            if held[h].says_same(&said[s])
                && Word::runs_match_audio(&held[h..h + 1], &said[s..s + 1])
            {
                push(h + 1, s + 1);
            }
            if let Some(count @ 2..) =
                said[s].spelling_in(&said_parts[s], &held[h..], &held_parts[h..])
                && Word::runs_match_audio(&held[h..h + count], &said[s..s + 1])
            {
                push(h + count, s + 1);
            }
            if let Some(count @ 2..) =
                held[h].spelling_in(&held_parts[h], &said[s..], &said_parts[s..])
                && Word::runs_match_audio(&held[h..h + 1], &said[s..s + count])
            {
                push(h + 1, s + count);
            }
            if let Some(count) =
                WrittenNumber::parse(&said[s].text).and_then(|n| n.said_in(&held_spoken, h))
                && Word::runs_match_audio(&held[h..h + count], &said[s..s + 1])
            {
                push(h + count, s + 1);
            }
            if let Some(count) =
                WrittenNumber::parse(&held[h].text).and_then(|n| n.said_in(&said_spoken, s))
                && Word::runs_match_audio(&held[h..h + 1], &said[s..s + count])
            {
                push(h + 1, s + count);
            }
            for end in h + 1..=held.len() {
                let slice = &held[h..end];
                if !Word::runs_match_audio(slice, &said[s..s + 1]) {
                    continue;
                }
                let continues = if slice.len() == 1 {
                    said[s].continues_word(&slice[0])
                        || is_number_prefix(&[slice[0].text.as_str()], &said[s].text)
                } else {
                    let texts: Vec<&str> = slice.iter().map(|word| word.text.as_str()).collect();
                    said_parts[s].rest_after(&held_parts[h..end]).is_some()
                        || super::layer::remaining_digits(&said[s].text, texts.iter().copied())
                            .is_some()
                        || is_number_prefix(&texts, &said[s].text)
                };
                if continues {
                    push(end, s + 1);
                }
            }
        }
        if let Some(end) = best {
            return Some(if start == 0 { end } else { 0 });
        }
    }
    None
}

fn reaches_end(waiting: &[Word], said: &[Word]) -> bool {
    match (
        waiting.last().and_then(|word| word.span.as_ref()),
        said.last().and_then(|word| word.span.as_ref()),
    ) {
        (Some(old), Some(new)) => new.end >= old.end,
        (None, None) => true,
        _ => false,
    }
}

/// The opening words of a decode that say delivered words again.
struct Again {
    words: usize,
    retiming: Retiming,
}

struct DeliveredPrefix {
    words: usize,
    retiming: Option<Retiming>,
}

/// Marks a recognizer writes after a word.
const MARKS: [char; 6] = ['.', ',', '?', '!', ';', ':'];

/// How one decode stands in the agreement.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Standing {
    /// It left the last decode in force.
    Ignored,
    /// It became the last decode.
    Current,
    /// It became the last decode. It and the one before say the same words
    /// past speech neither named, which begins here.
    PastSkipped(u64),
    /// It became the last decode. Past the delivered words, it says what
    /// the one before said and no more.
    Settled,
}

/// One decoded word and where its audio sits in the stream.
#[derive(Clone)]
struct Word {
    text: String,
    span: Option<std::ops::Range<u64>>,
    inferred_from: Option<std::ops::Range<u64>>,
}

impl Word {
    fn new(text: impl Into<String>, span: Option<std::ops::Range<u64>>) -> Self {
        Self {
            text: text.into(),
            span,
            inferred_from: None,
        }
    }

    fn inferred(&self, text: &str, span: std::ops::Range<u64>) -> Self {
        Self {
            text: text.to_owned(),
            span: Some(span),
            inferred_from: self.inferred_from.clone().or_else(|| self.span.clone()),
        }
    }

    fn holds_digit_or_symbol(&self) -> bool {
        self.text
            .trim_end_matches(MARKS)
            .contains(|character: char| {
                character.is_ascii_digit()
                    || !(character.is_alphanumeric() || matches!(character, '\'' | '’'))
            })
    }

    fn says_same(&self, other: &Self) -> bool {
        says_same(&self.text, &other.text)
    }

    fn trailing_covered(&self, words: &[Self]) -> usize {
        words
            .iter()
            .rev()
            .take_while(|word| self.covers(word))
            .count()
    }

    fn trailing_touched(&self, words: &[Self]) -> usize {
        words
            .iter()
            .rev()
            .take_while(|word| !self.lies_apart_from(word))
            .count()
    }

    fn repeats_number(&self, delivered: &[Self]) -> bool {
        let suffix = self.text.rsplit('-').next().unwrap_or_default();
        let Some(number) = WrittenNumber::parse(suffix) else {
            return false;
        };
        let covered = &delivered[delivered.len() - self.trailing_touched(delivered)..];
        let said = SpokenWords::from_words(covered.iter().map(|old| {
            if self.shares_audio(old) {
                without_closing_mark(&old.text)
            } else {
                &old.text
            }
        }));
        (0..covered.len()).any(|i| number.said_in(&said, i) == Some(covered.len() - i))
    }

    fn spelling_in(
        &self,
        written: &SpokenParts,
        words: &[Self],
        parts: &[SpokenParts],
    ) -> Option<usize> {
        if self.span.is_none() {
            return written
                .said_in(parts)
                .filter(|&count| words[..count].iter().all(|word| word.span.is_none()));
        }
        written.said_in_window(parts, |count| {
            words[..count].iter().all(|word| self.shares_audio(word))
        })
    }

    fn continues_word(&self, earlier: &Self) -> bool {
        SpokenParts::of(&self.text)
            .rest_after(&[SpokenParts::of(&earlier.text)])
            .is_some()
            || super::layer::remaining_digits(
                self.text.trim_end_matches(MARKS),
                std::iter::once(earlier.text.as_str()),
            )
            .is_some()
            || continues_written_number(&earlier.text, &self.text)
    }

    fn includes_fragments(&self, words: &[Self]) -> usize {
        if words.len() < 2 || !self.shares_audio(&words[0]) || !self.shares_audio(&words[1]) {
            return 0;
        }
        let text = self.text.trim_end_matches(MARKS);
        let heard = words.iter().take_while(|w| self.shares_audio(w));
        let matched = if text.chars().all(char::is_uppercase) {
            let mut letters = text.chars();
            heard
                .take_while(|word| {
                    let part = word.text.trim_end_matches(MARKS);
                    is_capital(part) && letters.any(|letter| part.starts_with(letter))
                })
                .count()
        } else if self.holds_digit_or_symbol() {
            SpokenParts::of(&self.text).fragments(heard.map(|w| w.text.as_str()))
        } else {
            return 0;
        };
        if matched >= 2 && words[..matched].iter().any(|w| self.covers(w)) {
            matched
        } else {
            0
        }
    }

    fn source(&self) -> Option<&std::ops::Range<u64>> {
        self.inferred_from.as_ref().or(self.span.as_ref())
    }

    fn covers(&self, other: &Self) -> bool {
        self.span
            .as_ref()
            .zip(other.span.as_ref())
            .is_some_and(|(span, other)| span.contains(&u64::midpoint(other.start, other.end)))
    }

    /// How far a word's timed edges drift between decodes.
    const DRIFT: u64 = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;

    fn shares_audio(&self, other: &Self) -> bool {
        self.span
            .as_ref()
            .zip(other.span.as_ref())
            .is_some_and(|(a, b)| a.start < b.end && b.start < a.end)
    }

    /// Whether the two share more audio than their edges drift.
    fn overlaps_past_drift(&self, other: &Self) -> bool {
        self.span
            .as_ref()
            .zip(other.span.as_ref())
            .is_some_and(|(this, other)| {
                this.start.max(other.start) + Self::DRIFT < this.end.min(other.end)
            })
    }

    /// Whether the two are timed apart, beyond their drifting edges.
    fn lies_apart_from(&self, other: &Self) -> bool {
        self.span
            .as_ref()
            .zip(other.span.as_ref())
            .is_some_and(|(this, other)| {
                other.end + Self::DRIFT <= this.start || this.end + Self::DRIFT <= other.start
            })
    }

    /// Whether two word runs occupy compatible audio for an exact spelling match.
    /// Either untimed run matches. Timed runs must overlap overall, and each timed
    /// word must lie within [`Self::DRIFT`] of at least one timed word in the other run.
    fn runs_match_audio(left: &[Self], right: &[Self]) -> bool {
        let span_of = |words: &[Self]| -> Option<std::ops::Range<u64>> {
            words.iter().filter_map(|word| word.span.as_ref()).fold(
                None,
                |whole: Option<std::ops::Range<u64>>, span| {
                    Some(match whole {
                        Some(whole) => whole.start.min(span.start)..whole.end.max(span.end),
                        None => span.clone(),
                    })
                },
            )
        };
        let (Some(left_span), Some(right_span)) = (span_of(left), span_of(right)) else {
            return true;
        };
        if left_span.start >= right_span.end || right_span.start >= left_span.end {
            return false;
        }
        let near = |a: &[Self], b: &[Self]| {
            a.iter().all(|word| {
                word.span.is_none()
                    || b.iter()
                        .any(|other| other.span.is_some() && !word.lies_apart_from(other))
            })
        };
        near(left, right) && near(right, left)
    }

    /// This word, ending in the marks `word` ends in instead of its own.
    fn with_marks_of(mut self, word: &Self) -> Self {
        let unmarked = |text: &str| text.trim_end_matches(MARKS).len();
        let marks = &word.text[unmarked(&word.text)..];
        self.text = format!("{}{marks}", &self.text[..unmarked(&self.text)]);
        self
    }
}

fn has_pause_gap(before: &Word, after: &Word) -> bool {
    let pause_gap = (loudness::TRIM_SILENCE_FRAMES * TRIM_FRAME_SAMPLES) as u64;
    matches!(
        (&before.span, &after.span),
        (Some(before), Some(after)) if after.start.saturating_sub(before.end) >= pause_gap
    )
}

/// Pulls a delivery boundary back out of a spoken number phrase that straddles
/// `split` in `current`, never moving before `start` or across a trim-length
/// pause.
fn before_split_number(current: &[Word], start: usize, split: usize) -> usize {
    if split <= start || split >= current.len() {
        return split;
    }
    if has_pause_gap(&current[split - 1], &current[split]) {
        return split;
    }
    split_number_start(current.len(), split, |i| current[i].text.as_str())
        .map_or(split, |phrase| phrase.max(start))
}

fn before_open_number(current: &[Word], start: usize) -> Option<usize> {
    let from = (1..current.len())
        .rfind(|&index| has_pause_gap(&current[index - 1], &current[index]))
        .unwrap_or(0);
    let tail = &current[from..];
    let phrase = from + open_number_start(tail.len(), |i| tail[i].text.as_str())?;
    let held = phrase.max(start);
    (held < current.len()).then_some(held)
}

/// One segment for a run of words. Its span is `None` when either end
/// lacks a timing, and it keeps each word's timing when every word has one.
fn segment_of(words: &[Word]) -> Option<TranscriptSegment> {
    let sources = words
        .iter()
        .enumerate()
        .filter_map(|(i, word)| word.inferred_from.clone().map(|span| (i, span)));
    let timed: Option<Vec<(String, std::ops::Range<u64>)>> = words
        .iter()
        .map(|word| Some((word.text.clone(), word.span.clone()?)))
        .collect();
    if let Some(timed) = timed {
        return Some(TranscriptSegment::timed(&timed)?.with_inferred_sources(sources));
    }
    let texts: Vec<String> = words.iter().map(|word| word.text.clone()).collect();
    let span = match (words.first(), words.last()) {
        (
            Some(Word {
                span: Some(first), ..
            }),
            Some(Word {
                span: Some(last), ..
            }),
        ) => Some(first.start..last.end.max(first.start)),
        _ => None,
    };
    Some(TranscriptSegment::spanned(&texts, span)?.with_inferred_sources(sources))
}

/// How many leading words two decodes agree on, zero when they agree on
/// nothing.
fn lcp(previous: &[Word], current: &[Word]) -> usize {
    previous
        .iter()
        .zip(current)
        .take_while(|(left, right)| spoken(&left.text) == spoken(&right.text))
        .count()
}

fn says_same(left: &str, right: &str) -> bool {
    if left
        .trim_end_matches(MARKS)
        .eq_ignore_ascii_case(right.trim_end_matches(MARKS))
    {
        return true;
    }
    let left = SpokenParts::of(left);
    let right = SpokenParts::of(right);
    left.said_by(&right) || right.said_by(&left)
}

/// Without timestamps, "in" after `check-in` could be a new word.
fn said_in_pieces(joined: &Word, words: &[Word]) -> Option<usize> {
    joined.span.as_ref()?;
    if !joined.text.contains('-') {
        if !joined
            .text
            .trim_end_matches(MARKS)
            .chars()
            .all(char::is_alphabetic)
        {
            return None;
        }
        let mut letters = spoken_chars(&joined.text).peekable();
        for (index, part) in words.iter().enumerate() {
            let text = part.text.trim_end_matches(MARKS);
            if !joined.covers(part) || text.is_empty() || !text.chars().all(char::is_alphabetic) {
                return None;
            }
            if !spoken_chars(&part.text).all(|letter| letters.next() == Some(letter)) {
                return None;
            }
            if letters.peek().is_none() {
                return (index > 0).then_some(index + 1);
            }
        }
        return None;
    }
    let timed = words.iter().take_while(|word| word.span.is_some());
    pieces_said(&joined.text, timed.map(|word| word.text.as_str()))
}

fn pieces_said<'a>(joined: &str, mut words: impl Iterator<Item = &'a str>) -> Option<usize> {
    if !joined.contains('-') {
        return None;
    }
    let mut said: Option<&str> = None;
    let mut count = 0;
    let mut pieces = joined.split('-').peekable();
    while let Some(piece) = pieces.next() {
        if piece.is_empty()
            || pieces.peek().is_some() && piece.ends_with(MARKS)
            || said.is_some_and(ends_sentence)
        {
            return None;
        }
        let word = words.next()?;
        if !SpokenParts::of(piece).said_by(&SpokenParts::of(word)) {
            return None;
        }
        said = Some(word);
        count += 1;
    }
    Some(count)
}

/// Counts words aligned with `delivered`, not identical words. A spelling
/// or number can span several words on either side.
/// Returns `None` if `words` runs out first.
fn said_through(delivered: &[Word], words: &[Word]) -> Option<usize> {
    if delivered.is_empty() {
        return Some(0);
    }
    let was_parts: Vec<_> = delivered
        .iter()
        .map(|word| SpokenParts::of(&word.text))
        .collect();
    let said_parts: Vec<_> = words
        .iter()
        .map(|word| SpokenParts::of(&word.text))
        .collect();
    let was_spoken = std::cell::LazyCell::new(|| {
        SpokenWords::from_words(delivered.iter().map(|word| word.text.as_str()))
    });
    let said_spoken = std::cell::LazyCell::new(|| {
        SpokenWords::from_words(words.iter().map(|word| word.text.as_str()))
    });
    let (mut was, mut said) = (0, 0);
    while was < delivered.len() {
        if said >= words.len() {
            return None;
        }
        if let Some(count @ 2..) =
            words[said].spelling_in(&said_parts[said], &delivered[was..], &was_parts[was..])
            && Word::runs_match_audio(&delivered[was..was + count], &words[said..said + 1])
        {
            was += count;
            said += 1;
        } else if let Some(count @ 2..) =
            delivered[was].spelling_in(&was_parts[was], &words[said..], &said_parts[said..])
            && Word::runs_match_audio(&delivered[was..was + 1], &words[said..said + count])
        {
            was += 1;
            said += count;
        } else if let Some(count @ 2..) =
            WrittenNumber::parse(&words[said].text).and_then(|n| n.said_in(&was_spoken, was))
            && Word::runs_match_audio(&delivered[was..was + count], &words[said..said + 1])
        {
            was += count;
            said += 1;
        } else if let Some(count @ 2..) =
            WrittenNumber::parse(&delivered[was].text).and_then(|n| n.said_in(&said_spoken, said))
            && Word::runs_match_audio(&delivered[was..was + 1], &words[said..said + count])
        {
            was += 1;
            said += count;
        } else if let Some(count) = said_in_pieces(&words[said], &delivered[was..])
            && Word::runs_match_audio(&delivered[was..was + count], &words[said..said + 1])
        {
            was += count;
            said += 1;
        } else if let Some(count) = said_in_pieces(&delivered[was], &words[said..])
            && Word::runs_match_audio(&delivered[was..was + 1], &words[said..said + count])
        {
            was += 1;
            said += count;
        } else {
            was += 1;
            said += 1;
        }
    }
    Some(said)
}

/// A final period can change between decodes, but `toml` cannot confirm `.toml`.
fn spoken(word: &str) -> String {
    spoken_chars(word).collect()
}

fn spoken_chars(word: &str) -> impl Iterator<Item = char> + '_ {
    word.trim_end_matches(|c: char| !c.is_alphanumeric())
        .chars()
        .filter(|&c| c == '.' || c.is_alphanumeric())
        .flat_map(char::to_lowercase)
}

/// No time on wasm, where `Instant::now` panics.
fn timed<T>(work: impl FnOnce() -> T) -> (T, Option<u128>) {
    #[cfg(not(target_family = "wasm"))]
    {
        let started = std::time::Instant::now();
        let value = work();
        (value, Some(started.elapsed().as_millis()))
    }
    #[cfg(target_family = "wasm")]
    (work(), None)
}

fn log_step<'a>(
    decoded: u64,
    decode_ms: Option<u128>,
    behind: u64,
    heard: usize,
    skipped: Option<u64>,
    released: impl IntoIterator<Item = &'a TranscriptSegment>,
    settled: bool,
) {
    let millis = |samples: u64| canonical_duration(samples).as_millis();
    tracing::debug!(
        buffer_ms = millis(decoded),
        decode_ms,
        behind_ms = millis(behind),
        heard,
        skipped_ms = skipped.map(millis),
        words = released
            .into_iter()
            .map(|segment| segment.as_str().split_whitespace().count())
            .sum::<usize>(),
        settled,
        "decode step"
    );
}

/// Whether a timed word sequence exceeds the hallucination density cutoff.
fn crammed(words: &[Word]) -> bool {
    words.windows(CRAMMED_WORDS).any(|run| {
        let (Some(first), Some(last)) = (&run[0].span, &run[run.len() - 1].span) else {
            return false;
        };
        last.end.saturating_sub(first.start) < CRAMMED_SPAN_SAMPLES
    })
}

fn strip_delivered_overlap(delivered: &Delivered, mut words: Vec<Word>) -> Vec<Word> {
    let Some(through) = delivered.through() else {
        return words;
    };
    let tail = delivered.words();
    let max_overlap = words
        .iter()
        .take_while(|word| {
            word.span
                .as_ref()
                .is_some_and(|span| span.start <= through + Word::DRIFT)
        })
        .count()
        .min(tail.len());
    for count in (1..=max_overlap).rev() {
        let was = &tail[tail.len() - count..];
        let said = &words[..count];
        if lcp(was, said) == count {
            words.drain(..count);
            break;
        }
    }
    words
}

fn splice_reheard(mut reheard: Vec<Word>, after_words: Vec<Word>) -> Vec<Word> {
    if reheard.is_empty() {
        return after_words;
    }
    if after_words.is_empty() {
        return reheard;
    }
    if let Some(reheard_end) = reheard
        .last()
        .and_then(|word| word.span.as_ref())
        .map(|span| span.end)
    {
        if let Some(from) = after_words.iter().position(|word| {
            word.span
                .as_ref()
                .is_some_and(|span| span.start >= reheard_end)
        }) {
            reheard.extend(after_words.into_iter().skip(from));
        }
        return reheard;
    }
    if reheard.len() + TOLERATED_LOSS < after_words.len() {
        after_words
    } else {
        reheard
    }
}

fn skipped_past(
    loudness: &Loudness,
    buffer_start: u64,
    through: Option<u64>,
    opening: u64,
    reheard: Option<u64>,
    undelivered: &[Word],
) -> Option<u64> {
    let from = through
        .map(|end| end + Word::DRIFT)
        .unwrap_or(buffer_start)
        .max(opening);
    let reheard = reheard.filter(|&at| through.is_none_or(|end| end <= at));
    skipped::unheard_speech(
        loudness,
        FrameGrid::new(buffer_start),
        undelivered,
        from,
        reheard,
    )
    .map(|span| span.start)
}

/// The waiting words that `said` doesn't repeat, and what has to be heard for
/// them not to matter. A repeated word that only stretches over them is no
/// replacement.
fn left_out<'a>(
    waiting: &'a [Word],
    said: &'a [Word],
) -> impl Iterator<Item = (&'a [Word], SettledBy)> {
    let row_of = |new: &Word| {
        waiting
            .iter()
            .rposition(|old| old.says_same(new) && old.shares_audio(new))
    };
    let rows: Vec<_> = said.iter().map(row_of).collect();
    let last = rows.iter().copied().max().flatten();
    let words = waiting.chunks(1).enumerate();
    words.filter_map(move |(row, word)| {
        if rows.contains(&Some(row)) {
            return None;
        }
        let changed = said.iter().zip(&rows).filter(|(_, row)| row.is_none());
        let is_replaced = word[0]
            .span
            .as_ref()
            .is_some_and(|span| doubt::is_heard(span, changed.map(|(new, _)| new)));
        // The decode may not have reached the last ones yet.
        let settled_by = if is_replaced || last <= Some(row) {
            SettledBy::Audio
        } else {
            SettledBy::Spelling
        };
        Some((word, settled_by))
    })
}

/// How many leading words end before `at`, up to the first untimed one.
fn known_before(words: &[Word], at: u64) -> usize {
    words
        .iter()
        .take_while(|word| word.span.as_ref().is_some_and(|span| span.end <= at))
        .count()
}

/// How many leading words end before `at`. Untimed words count as heard.
fn heard_before(words: &[Word], at: u64) -> usize {
    words
        .iter()
        .take_while(|word| word.span.as_ref().is_none_or(|span| span.end <= at))
        .count()
}
