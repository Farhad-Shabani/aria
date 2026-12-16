//! Committing a transcript prefix only when two successive decodes of a
//! growing buffer agree on it (LocalAgreement-2).

use std::time::Duration;

use crate::audio::{RecordingReader, canonical_duration, canonical_samples};
use crate::cancel::CancelToken;
use crate::primitives::error_chain;

use super::layer::SpokenParts;
use super::sentences::{HeardBoundary, ends_sentence, without_closing_mark};
use super::{
    ChunkStep, Horizon, Hypothesis, Pull, Pulled, SILENCE_FLOOR, TimedWord, Transcript,
    TranscriptSegment, TranscriptUpdate, TranscriptionError, check_cancelled,
};

mod decode;
mod loudness;
mod opening;
mod skipped;
#[cfg(test)]
mod tests;
mod window;

use loudness::{FrameGrid, Loudness, Pause};
use opening::Opening;
pub use window::WindowOpening;

/// How much new audio each decode waits for, and how far the buffer may grow
/// before it is cut whether or not the speaker paused.
#[derive(Clone, Copy)]
pub struct Cadence {
    stride_samples: usize,
    max_buffer_samples: usize,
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
        }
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
    /// Where reading starts. No audio before it was ever read, so a
    /// lookback never reaches behind it.
    read_from: u64,
    buffer: Buffer,
    /// Stream position the last decode reached.
    decoded_end: u64,
    transcript: Vec<String>,
    /// A segment waiting for the next call, so a step carries one segment
    /// even when a trim or an ending produces two.
    pending_segment: Option<TranscriptSegment>,
    pending_preview: Option<(String, std::ops::Range<u64>)>,
    finished: bool,
    /// The engine times no words, so a lookback can't be split off. Every
    /// buffer from here on decodes alone.
    untimed: bool,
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
    agreement: Agreement,
}

impl Buffer {
    fn new(start: u64) -> Self {
        Self {
            pause_level: None,
            reheard_skipped: None,
            agreement: Agreement {
                start,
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
/// count from the start of `audio`. A word timed wholly in the silence is
/// dropped, since nobody spoke there.
fn decode_after_silence(
    audio: &[f32],
    silence: usize,
    decode: &mut impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
) -> Result<Hypothesis, TranscriptionError> {
    if silence == 0 {
        return decode(audio);
    }
    let mut window = vec![0.0; silence];
    window.extend_from_slice(audio);
    let hypothesis = decode(&window)?;
    let texts: Vec<&str> = hypothesis.as_str().split_whitespace().collect();
    // Unpaired or impossible timings make the decode untimed. It keeps all
    // its text.
    let whole = 0..window.len() as u64;
    let timed = texts.len() == hypothesis.words().len()
        && hypothesis
            .words()
            .iter()
            .all(|word| word.span_in(whole.clone()).is_ok());
    if !timed {
        return Ok(hypothesis);
    }
    let shift = canonical_duration(silence as u64).as_secs_f32();
    let back = |at: f32| (at - shift).max(0.0);
    let (texts, words): (Vec<&str>, Vec<TimedWord>) = texts
        .into_iter()
        .zip(hypothesis.words())
        .filter(|(_, word)| word.end > shift)
        .map(|(text, word)| {
            let timing = TimedWord {
                start: back(word.start),
                end: back(word.end),
            };
            (text, timing)
        })
        .unzip();
    Ok(Hypothesis::with_words(texts.join(" "), words))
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
            read_from: 0,
            buffer: Buffer::new(0),
            decoded_end: 0,
            transcript: Vec::new(),
            pending_segment: None,
            pending_preview: None,
            finished: false,
            untimed: false,
        }
    }

    /// Whether a skip is allowed: only while nothing was decoded since
    /// reading last started, so a skip loses no heard word.
    pub(super) fn skips(&self) -> bool {
        !self.finished && self.decoded_end == self.read_from && self.pending_segment.is_none()
    }

    /// Starts afresh at `at`, past the speech heard so far, as a buffer
    /// that opens there. Only asked when [`Self::skips`] allows it.
    pub(super) fn skip_before(&mut self, at: u64) {
        self.read_from = at;
        self.buffer = Buffer::new(at);
        self.decoded_end = at;
        self.pending_preview = None;
    }

    /// The earliest position a reader may still need. Never decreases: a
    /// cut lands at or after the opening, so the next lookback starts no
    /// earlier. A cap-forced trim moves the opening past a segment nobody
    /// has taken yet, whose reader still wants its audio. A reader also
    /// wants the audio of a word waiting for a second decode, which a
    /// lookback decode may time before the buffer.
    pub(super) fn retained_from(&self) -> u64 {
        let pending = self
            .pending_segment
            .as_ref()
            .and_then(TranscriptSegment::source_window)
            .map(|span| span.start);
        let waiting = self
            .buffer
            .agreement
            .waiting()
            .iter()
            .filter_map(|word| word.span.as_ref())
            .map(|span| span.start);
        waiting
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
        let lookback = self.buffer.agreement.lookback.as_ref()?;
        let from = lookback.from.max(self.lookback_reach(self.buffer.start()));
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
            .next_within(recording, cancel, pull, decode)?
            .map(|pulled| match pulled {
                Pulled::Update(step) => step,
                Pulled::AtHorizon => unreachable!("an unbounded pull has no horizon"),
            }))
    }

    pub(super) fn next_within(
        &mut self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        pull: Pull,
        mut decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<Pulled<ChunkStep>>, TranscriptionError> {
        let previews = pull.previews;
        if previews {
            check_cancelled(cancel)?;
        }
        if let Some(segment) = self.pending_segment.take() {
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
            return Ok(None);
        }
        loop {
            let step = match self.await_stride(recording, cancel, pull.horizon)? {
                Stride::Through(available) => {
                    let closing = recording.reached_end() && available == recording.held_to();
                    self.step(
                        recording,
                        available,
                        closing,
                        pull.horizon,
                        cancel,
                        &mut decode,
                    )?
                }
                // The last decode ran before capture ended, without the pad.
                // Decode once more, with it.
                Stride::Tail if self.opening.closing_pad() > 0 && self.has_waiting_words() => self
                    .step(
                        recording,
                        self.decoded_end,
                        true,
                        pull.horizon,
                        cancel,
                        &mut decode,
                    )?,
                Stride::Tail => self.finish_after(None)?,
                Stride::Bounded => return Ok(Some(Pulled::AtHorizon)),
                Stride::Ended(at) => self.end(at),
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

    /// Waits for one more stride of audio within `horizon`, and says what
    /// the next decode may read.
    fn await_stride(
        &self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        horizon: Horizon,
    ) -> Result<Stride, TranscriptionError> {
        check_cancelled(cancel)?;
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

    /// One decode of the buffer up to `available`. A `closing` decode
    /// releases every word still waiting. `None` when it delivered nothing.
    fn step(
        &mut self,
        recording: &RecordingReader,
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
        let loudness = Loudness::of(recording.span(self.buffer.start()..available));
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

        // Only the closing decode gets the pad. Padding every stride would
        // add a second of audio to each decode.
        let silence = if closing {
            self.opening.closing_pad()
        } else {
            0
        };
        let (hypothesis, decode_ms) =
            timed(|| decode_after_silence(recording.span(decode_from..available), silence, decode));
        let hypothesis = hypothesis?;
        check_cancelled(cancel)?;
        if hypothesis.words().is_empty() && !hypothesis.as_str().trim().is_empty() {
            self.untimed = true;
        }
        let heard = self.read_decode(&hypothesis, decode_from, pause);
        let heard_count = heard.len();
        let skipped = self.skipped_speech(&loudness, &heard);
        let (confirmed, standing) = self.buffer.agreement.agree(heard, skipped);
        let confirmed = self.commit(confirmed);
        // Relative to this decode's window, so it is read before the trim
        // moves the window on.
        let skipped_in_window = skipped.map(|at| at - self.buffer.start());
        let step = if closing {
            self.finish_after(confirmed)?
        } else {
            let tail = self.trim_when_due(recording, &loudness, pause, available, standing);
            self.one_at_a_time(confirmed, tail)
                .map(|segment| ChunkStep {
                    update: Some(TranscriptUpdate::Finalized(segment)),
                    transcript: None,
                })
        };
        // A step hands out one segment and parks any second for the next call.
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
            [released, self.pending_segment.as_ref()],
            standing == Standing::Settled,
        );
        Ok(step)
    }

    /// The decode's words at their stream positions, untimed when timings
    /// do not align. A lookback decode keeps only the buffer's own words,
    /// and reads the cut from the one before them. Empty when none can go
    /// out.
    fn read_decode(
        &mut self,
        hypothesis: &Hypothesis,
        decoded_from: u64,
        pause: BufferPause,
    ) -> Vec<Word> {
        let pause_end = match pause {
            BufferPause::None => None,
            BufferPause::Unbroken => {
                tracing::debug!("buffer holds only the pause; decode ignored");
                return Vec::new();
            }
            BufferPause::BrokenAt(at) => Some(at),
        };
        let mut words = self.words_of(hypothesis, decoded_from);
        let buffer_start = self.buffer.start();
        if decoded_from < buffer_start {
            if words.iter().any(|word| word.span.is_none()) {
                tracing::debug!("lookback decode has an untimed word; buffers decode alone");
                self.untimed = true;
                self.buffer.agreement.lookback = None;
                return Vec::new();
            }
            // Split before alignment, or the lookback can discard a new extension.
            decode::split_extension(&mut words, &self.buffer.agreement.delivered, buffer_start);
            // The delivered words place the split when the decode says
            // them again. Otherwise only its timings are left.
            let again = self.buffer.agreement.delivered_again(
                &words,
                Some(LookbackWindow {
                    from: decoded_from,
                    pause_end,
                }),
            );
            if let Some(again) = &again {
                self.buffer.agreement.remember(again, &words);
            }
            let by_text = again.map(|again| again.words);
            let buffer_words = by_text.unwrap_or_else(|| {
                words
                    .iter()
                    .position(|word| {
                        word.span
                            .as_ref()
                            .is_some_and(|span| span.start >= buffer_start)
                    })
                    .unwrap_or(words.len())
            });
            tracing::debug!(
                by_text = by_text.is_some(),
                before = buffer_words,
                "lookback split"
            );
            if let Some(lookback) = &mut self.buffer.agreement.lookback {
                // The word before the cut went out in an earlier decode, so a
                // mark written on it here is not known to be on that word.
                lookback.boundary_at_cut = buffer_words
                    .checked_sub(1)
                    .map(|before| HeardBoundary::from(Some(ends_sentence(&words[before].text))));
            }
            words.drain(..buffer_words);
        }
        if crammed(&words) {
            tracing::debug!(words = words.len(), "decode invented words");
            return Vec::new();
        }
        words
    }

    fn words_of(&self, hypothesis: &Hypothesis, from: u64) -> Vec<Word> {
        let texts: Vec<&str> = hypothesis.as_str().split_whitespace().collect();
        let mut spans = self
            .spans_of(hypothesis, from, texts.len())
            .map(Vec::into_iter);
        texts
            .iter()
            .map(|text| Word::new(*text, spans.as_mut().and_then(Iterator::next)))
            .collect()
    }

    /// Where each word sits in the decoded audio, which opened at `from`.
    /// A decode with any impossible timing counts as untimed: its text
    /// still agrees.
    fn spans_of(
        &self,
        hypothesis: &Hypothesis,
        from: u64,
        words: usize,
    ) -> Option<Vec<std::ops::Range<u64>>> {
        if hypothesis.words().len() != words {
            return None;
        }
        let spans: Result<Vec<_>, TranscriptionError> = hypothesis
            .words()
            .iter()
            .map(|word| word.span_in(from..self.decoded_end))
            .collect();
        spans
            .inspect_err(|error| {
                tracing::debug!(error = %error_chain(error), "decode timings are impossible; heard untimed");
            })
            .ok()
    }

    fn commit(&mut self, segment: Option<TranscriptSegment>) -> Option<TranscriptSegment> {
        let mut segment = segment?;
        // A word kept from a lookback decode may open before the buffer.
        let from = segment.span().map_or(self.buffer.start(), |span| {
            span.start.min(self.buffer.start())
        });
        segment.source_window = Some(from..self.decoded_end);
        self.transcript.push(segment.as_str().to_owned());
        Some(segment)
    }

    /// Returns the tail a cap cut delivers unconfirmed.
    fn trim_when_due(
        &mut self,
        recording: &RecordingReader,
        loudness: &Loudness,
        opened_in: BufferPause,
        available: u64,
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
                agreement,
            };
            return None;
        }
        if let Standing::PastSkipped(skipped) = standing {
            self.rehear_skipped(skipped, recording, loudness);
            return None;
        }
        if available - self.buffer.start() >= self.cadence.max_buffer_samples as u64 {
            return self.cap_cut(recording, loudness, opened_in, available);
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

    /// The buffer must go whether or not the speaker paused. The unconfirmed
    /// tail goes out, and the cut lands a little before the last delivered
    /// word or the skipped speech, whichever comes first. A later cut would
    /// lose short words the model missed in between. Without timings the cut
    /// lands at the end: an earlier one would re-decode words just typed.
    /// Skipped speech too near the opening to cut before is ignored, or the
    /// words heard after it would be lost.
    fn cap_cut(
        &mut self,
        recording: &RecordingReader,
        loudness: &Loudness,
        opened_in: BufferPause,
        available: u64,
    ) -> Option<TranscriptSegment> {
        let skipped = self
            .skipped_speech(loudness, &self.buffer.agreement.candidate)
            .filter(|&at| at.saturating_sub(CUT_OVERLAP_SAMPLES) > self.buffer.start());
        let tail = self.buffer.agreement.take_tail(skipped);
        let tail = self.commit(tail);
        let cut = self
            .cut_before(skipped)
            .map_or(available, |through| through.min(available));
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
        let agreement = self.buffer.agreement.next_buffer(cut, lookback);
        self.buffer = Buffer {
            pause_level,
            reheard_skipped: skipped,
            agreement,
        };
        tail
    }

    /// Where a cut lands so the next buffer hears the last delivered word
    /// whole and opens before `skipped`. `None` when both lie too near the
    /// opening to cut before.
    fn cut_before(&self, skipped: Option<u64>) -> Option<u64> {
        [self.buffer.agreement.delivered_through, skipped]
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
    fn rehear_skipped(&mut self, skipped: u64, recording: &RecordingReader, loudness: &Loudness) {
        let Some(cut) = self.cut_before(Some(skipped)) else {
            self.buffer.reheard_skipped = Some(skipped);
            return;
        };
        let lookback = self.lookback_before(cut, recording, loudness);
        let agreement = self
            .buffer
            .agreement
            .next_buffer_keeping_waiting(cut, lookback);
        self.buffer = Buffer {
            pause_level: None,
            reheard_skipped: Some(skipped),
            agreement,
        };
    }

    /// Where speech the model skipped begins, past what was delivered: the
    /// first stretch of speech no word of `heard` covers. Nothing within a
    /// stride of the opening counts, or a buffer the model keeps skipping
    /// the start of would never move on. A buffer that opened in a pause
    /// starts on no sound, so all its speech counts, or the words after a
    /// skipped first word would go out ahead of it.
    fn skipped_speech(&self, loudness: &Loudness, heard: &[Word]) -> Option<u64> {
        let opening = match self.buffer.pause_level {
            Some(_) => self.buffer.start(),
            None => self.buffer.start() + self.cadence.stride_samples as u64,
        };
        let from = self
            .buffer
            .agreement
            .delivered_through
            .unwrap_or(self.buffer.start())
            .max(opening);
        skipped::unheard_speech(
            loudness,
            FrameGrid::new(self.buffer.start()),
            heard,
            from,
            self.buffer.reheard_skipped,
        )
    }

    /// A step carries one segment. When it produced two, the second waits
    /// for the next call.
    fn one_at_a_time(
        &mut self,
        first: Option<TranscriptSegment>,
        second: Option<TranscriptSegment>,
    ) -> Option<TranscriptSegment> {
        match (first, second) {
            (Some(first), Some(second)) => {
                self.pending_segment = Some(second);
                Some(first)
            }
            (first, second) => first.or(second),
        }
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
    fn end(&mut self, at: u64) -> Option<ChunkStep> {
        let tail = match self.buffer.agreement.waiting_words {
            WaitingWords::Heard => self.buffer.agreement.take_tail(Some(at)),
            WaitingWords::SaidAgain(count) => self.buffer.agreement.take_said_again(count, at),
        };
        let tail = self.commit(tail);
        // What the decodes heard past the end, or left out, stays out of
        // the provisional text too.
        self.skip_before(self.decoded_end);
        tail.map(|segment| ChunkStep {
            update: Some(TranscriptUpdate::Finalized(segment)),
            transcript: None,
        })
    }

    fn has_waiting_words(&self) -> bool {
        !self.buffer.agreement.tail_range(None).is_empty()
    }

    /// Delivers whatever was never confirmed by a second decode, plus the
    /// final transcript. Reading the decode in force means a last decode
    /// that returned empty still delivers the tail from the last good one.
    fn finish_after(
        &mut self,
        committed: Option<TranscriptSegment>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        let tail = self.buffer.agreement.take_tail(None);
        let tail = self.commit(tail);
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
                .one_at_a_time(committed, tail)
                .map(TranscriptUpdate::Finalized),
            transcript,
        }))
    }
}

/// LocalAgreement-2 over one buffer: a word leaves once two successive
/// decodes agree on it.
///
/// Each decode is lined up by text with the delivered words its audio
/// covers, and what follows them is new. Timings place cuts, and decide
/// only what text leaves open.
#[derive(Default)]
struct Agreement {
    /// The latest hypothesis, including retained speech.
    candidate: Vec<Word>,
    /// Prefix excluded from delivery, including words covering delivered audio.
    emitted: usize,
    /// Set once a decode that no delivered text could place is placed by
    /// its word timings alone, and kept for the rest of the buffer. From
    /// then on the words before `emitted` are not known to repeat delivered
    /// text, so a later decode's new words begin right after the last
    /// delivered word, or else after the delivered audio.
    timing_recovery: bool,
    /// Delivered words a decode may hear again: the last ones from before
    /// the buffer's cut, then the buffer's own. Each keeps the timing of
    /// the latest decode that said it again unchanged.
    delivered: Vec<Word>,
    /// How many of `delivered` went out before the buffer's cut.
    carried: usize,
    /// Stream position the buffer opens at.
    start: u64,
    lookback: Option<Lookback>,
    /// Where the last delivered word's audio ends. `None` until a timed
    /// word is delivered, and again once an untimed one is: its end is
    /// unknown, and a cut before it would deliver it twice.
    delivered_through: Option<u64>,
    /// The last decode ignored for dropping part of its window.
    dropped: Option<Vec<Word>>,
    /// What the last decode made of the words waiting.
    waiting_words: WaitingWords,
}

/// What the last decode made of the words waiting.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum WaitingWords {
    /// It became the decode in force.
    #[default]
    Heard,
    /// It was ignored, and said this many of them again, from the first.
    SaidAgain(usize),
}

impl Agreement {
    /// The agreement for the buffer after this one. It keeps the delivered
    /// words a decode from `lookback` may hear again, never fewer than
    /// `CARRIED_WORDS`.
    fn next_buffer(&mut self, start: u64, lookback: u64) -> Self {
        let heard_again = self
            .delivered
            .iter()
            .rposition(|word| word.span.as_ref().is_none_or(|span| span.end <= lookback))
            .map_or(0, |before| before + 1);
        let kept = heard_again.min(self.delivered.len().saturating_sub(CARRIED_WORDS));
        let delivered = self.delivered.split_off(kept);
        Self {
            carried: delivered.len(),
            start,
            lookback: Some(Lookback {
                from: lookback,
                boundary_at_cut: None,
            }),
            delivered,
            delivered_through: self.delivered_through,
            ..Self::default()
        }
    }

    /// [`Self::next_buffer`], also keeping the waiting words, which lie
    /// past the cut. A decode that opens with them confirms them rather
    /// than hearing them afresh.
    fn next_buffer_keeping_waiting(&mut self, start: u64, lookback: u64) -> Self {
        let mut waiting = std::mem::take(&mut self.candidate);
        waiting.drain(..std::mem::take(&mut self.emitted));
        Self {
            candidate: waiting,
            ..self.next_buffer(start, lookback)
        }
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
        let (first, clipped) = match lookback {
            Some(LookbackWindow { from, .. }) => {
                let first = self
                    .delivered
                    .iter()
                    .rposition(|word| word.span.as_ref().is_some_and(|span| span.end <= from))
                    .map_or(0, |before| before + 1);
                let clipped = self.delivered[first..]
                    .first()
                    .and_then(|word| word.span.as_ref())
                    .is_some_and(|span| span.start < from);
                (first, clipped)
            }
            None => {
                let first = self.delivered[..self.carried]
                    .iter()
                    .rposition(|word| word.span.as_ref().is_none_or(|span| span.end <= self.start))
                    .map_or(0, |before| before + 1);
                (first, false)
            }
        };
        let expected = &self.delivered[first..];
        if expected.is_empty() {
            return None;
        }
        let cut = lookback.map(|_| self.start);
        let opening = Opening::of(expected, clipped, self.waiting(), words, cut);
        if let Some(window) = lookback
            && let Some(span) = opening
                .pairs
                .first()
                .and_then(|&(_, said)| words[said].span.as_ref())
            && span.start >= self.start
        {
            // A match wholly inside the opening silence cannot be a new utterance.
            // A forced cut can land in speech, so only the waiting text can settle it.
            let old = match window.pause_end {
                Some(end) => span.start < end && span.end <= end,
                None => {
                    let by_timing = words
                        .iter()
                        .position(|word| {
                            word.span
                                .as_ref()
                                .is_some_and(|span| span.start >= self.start)
                        })
                        .unwrap_or(words.len());
                    opening.unlike_next[opening.words] < opening.unlike_next[by_timing]
                }
            };
            if !old {
                return None;
            }
        }
        let recent = expected.len().saturating_sub(CARRIED_WORDS);
        let kept = opening
            .pairs
            .iter()
            .filter(|&&(was, said)| was >= recent && lcp(&expected[was..], &words[said..]) > 0)
            .count();
        (opening.revised <= TOLERATED_LOSS || 2 * kept >= CARRIED_WORDS).then(|| Again {
            words: opening.words,
            pairs: opening
                .pairs
                .into_iter()
                .map(|(was, said)| (first + was, said))
                .collect(),
        })
    }

    /// Takes the latest decode's timing for each delivered word it says
    /// again unchanged. The decode that delivered a word heard it at its
    /// window's edge, where timing is worst.
    fn remember(&mut self, again: &Again, words: &[Word]) {
        for &(delivered, said) in &again.pairs {
            if lcp(&self.delivered[delivered..], &words[said..]) == 0 {
                continue;
            }
            let Some(span) = &words[said].span else {
                continue;
            };
            self.delivered[delivered].span = Some(span.clone());
            if delivered + 1 == self.delivered.len() {
                self.delivered_through = Some(span.end);
            }
        }
    }

    /// The latest decode's words still waiting for a second decode.
    fn waiting(&self) -> &[Word] {
        &self.candidate[self.emitted..]
    }

    /// Takes one decode. Returns the words it newly agrees on with the last
    /// one, and how the decode stands.
    ///
    /// With `skipped`, where speech the decode skipped begins, only the
    /// words before it go out: the ones past it would leave a hole behind.
    fn agree(
        &mut self,
        current: Vec<Word>,
        skipped: Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        let waiting = self.waiting();
        let said_again = (0..current.len())
            .map(|at| lcp(waiting, &current[at..]))
            .max()
            .unwrap_or(0);
        let agreed = self.take_decode(current, skipped);
        self.waiting_words = match agreed.1 {
            Standing::Ignored => WaitingWords::SaidAgain(said_again),
            Standing::Current | Standing::PastSkipped(_) | Standing::Settled => WaitingWords::Heard,
        };
        agreed
    }

    fn take_decode(
        &mut self,
        mut current: Vec<Word>,
        skipped: Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        // An empty decode — a dropped window, or one `read_decode` threw out —
        // leaves the last good decode in force, so the emptiness does not
        // stall the steps after it.
        if current.is_empty() {
            return (None, Standing::Ignored);
        }
        self.split_joined(&mut current);
        let retained_prefix_len = self.missing_prefix_len(&current);
        if let Some(count) = retained_prefix_len {
            current.splice(..0, self.candidate[..count].iter().cloned());
        }
        if self.dropped_window(&current) {
            // Two identical decodes in a row did not drop a word. The
            // decode in force named more than the audio holds.
            let again = self.dropped.as_deref().is_some_and(|dropped| {
                dropped.len() == current.len() && lcp(dropped, &current) == current.len()
            });
            if !again {
                self.dropped = Some(current);
                return (None, Standing::Ignored);
            }
        }
        self.dropped = None;
        let again = if self.emitted > 0 {
            self.delivered_again(&current, None)
        } else {
            None
        };
        let placement = self.placed(&current, again.as_ref().map(|again| again.words));
        if let Some(again) = again.as_ref().filter(|_| placement.is_some()) {
            self.remember(again, &current);
        }
        let recovered = placement.is_none();
        let (start, emitted) = match placement {
            Some(placement) => placement,
            None => {
                let Some(start) = self.after_delivered_audio(&current) else {
                    return (None, Standing::Ignored);
                };
                self.timing_recovery = true;
                (start, start)
            }
        };
        // Retained words have only one model observation; they remain provisional.
        let agreed = start
            + if retained_prefix_len.is_some() {
                0
            } else {
                lcp(self.waiting(), &current[start..])
            };
        let deliverable = match skipped {
            Some(at) => heard_before(&current[..agreed], at),
            None => agreed,
        };
        // A decode placed by timing alone has not agreed with anything yet.
        let settled = !recovered
            && agreed == current.len()
            && current.len() == self.candidate.len()
            && skipped.is_none();
        self.candidate = current;
        self.emitted = deliverable.max(emitted);
        let confirmed = self.deliver(start..deliverable);
        let standing = match skipped {
            _ if settled => Standing::Settled,
            Some(skipped) if agreed > deliverable => Standing::PastSkipped(skipped),
            _ => Standing::Current,
        };
        (confirmed, standing)
    }

    /// Splits the word of `decode` that joins words already heard back
    /// into them: the waiting words it merged, or else the delivered stem
    /// of a joined filename.
    fn split_joined(&self, decode: &mut Vec<Word>) {
        let Some(last) = self.delivered.last() else {
            return;
        };
        let waiting = self.waiting();
        if waiting.is_empty() || !decode::split_merged(decode, last, waiting) {
            decode::split_extension(decode, &self.delivered, self.start);
        }
    }

    fn missing_prefix_len(&self, current: &[Word]) -> Option<usize> {
        let anchor = current.get(..RESTORE_ANCHOR_WORDS)?;
        let opening = anchor[0].span.as_ref()?;
        for offset in self.emitted + RESTORE_MIN_MISSING_WORDS..self.candidate.len() {
            let Some(previous) = self.candidate.get(offset..offset + RESTORE_ANCHOR_WORDS) else {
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
            let uncovered = self.candidate[self.emitted..offset].iter().all(|word| {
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

    /// Where the decode's new words begin, and how many words count as out
    /// once it stands as the last decode. `again` counts its opening words
    /// that say delivered words again. Without it, the delivered words it
    /// repeats place it.
    ///
    /// `None` when no delivered text or anchored candidate locates the
    /// decode. Its word timings may still locate undelivered audio.
    fn placed(&self, current: &[Word], again: Option<usize>) -> Option<(usize, usize)> {
        // Once words are out, a lone repeated word is too little to place a
        // decode by: a heavily revised decode shows one by chance.
        let least = if self.emitted > 0 { 2 } else { 1 };
        let placement = again
            .or_else(|| self.repeated(current, least))
            .map(|repeated| (repeated, repeated));
        let nothing_out = self.emitted == 0 || self.delivered.len() == self.carried;
        if let Some((start, emitted)) = placement
            && (start > 0 || (nothing_out && !self.timing_recovery))
        {
            if self.timing_recovery && !self.anchored_at(current, start) {
                let through = self.after_delivered_audio(current)?;
                return Some((start.max(through), emitted.max(through)));
            }
            return Some((start, emitted));
        }
        tracing::debug!(
            heard = self.candidate.len(),
            current = current.len(),
            "decode lost its place"
        );
        None
    }

    fn anchored_at(&self, words: &[Word], end: usize) -> bool {
        let Some((word, delivered)) = end
            .checked_sub(1)
            .and_then(|index| words.get(index))
            .zip(self.delivered.last())
        else {
            return false;
        };
        if spoken(&word.text) != spoken(&delivered.text) {
            return false;
        }
        match (&word.span, &delivered.span) {
            (Some(word), Some(delivered)) => {
                word == delivered || (word.start < delivered.end && delivered.start < word.end)
            }
            _ => {
                end >= 2
                    && self.delivered.len() >= 2
                    && lcp(
                        &self.delivered[self.delivered.len() - 2..],
                        &words[end - 2..end],
                    ) == 2
            }
        }
    }

    /// How many opening words lie in delivered audio, going by timing alone.
    /// A word that starts within `HEARD_MARGIN_FRAMES` of the delivered end
    /// is new speech whose timing drifted, as in [`Self::opens_new_audio`].
    fn after_delivered_audio(&self, words: &[Word]) -> Option<usize> {
        let through = self.delivered_through?;
        let margin = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;
        let mut start = 0;
        for (index, word) in words.iter().enumerate() {
            let span = word.span.as_ref()?;
            if span.start + margin < through {
                start = index + 1;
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
        let carried = &self.delivered[self.delivered.len().saturating_sub(CARRIED_WORDS)..];
        for count in (least..=carried.len().min(words.len())).rev() {
            for at in (0..=carried.len() - count).rev() {
                let rest = carried.len() - at - count;
                if let Some(end) = self.opening_run(&carried[at..at + count], rest, words) {
                    return said_through(&carried[at + count..], &words[end..])
                        .map(|past| end + past);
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
    /// Once this buffer has delivered words, a full carried run may sit
    /// anywhere in its decode. Any run then counts only when new audio
    /// follows it and the `rest` of the carried words: an earlier copy of
    /// the phrase is followed by delivered audio. A fresh buffer repeats
    /// only a fragment at its opening.
    fn opening_run(&self, run: &[Word], rest: usize, words: &[Word]) -> Option<usize> {
        let count = run.len();
        let reach = if count >= CARRIED_WORDS && self.emitted > 0 {
            words.len()
        } else {
            count + REPEAT_REACH
        };
        let before_delivered_end = |word: &Word, edge: fn(&std::ops::Range<u64>) -> u64| match (
            &word.span,
            self.delivered_through,
        ) {
            (Some(span), Some(through)) => edge(span) < through,
            (None, _) => true,
            _ => false,
        };
        let last_delivered = |word: &Word| {
            self.delivered
                .last()
                .is_some_and(|last| spoken(&last.text) == spoken(&word.text))
        };
        (count..=reach.min(words.len())).find(|&end| {
            let first = &words[end - count];
            let last = &words[end - 1];
            lcp(run, &words[end - count..]) == count
                && before_delivered_end(first, |span| span.start)
                && (count > 1
                    || last_delivered(last)
                    || before_delivered_end(last, |span| span.end))
                && (self.emitted == 0 || self.opens_new_audio(words, end + rest))
        })
    }

    /// Whether the word at `end` starts past the delivered audio, within
    /// `HEARD_MARGIN_FRAMES`. True when there is no such word or no timing
    /// to compare.
    fn opens_new_audio(&self, words: &[Word], end: usize) -> bool {
        let margin = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;
        match (
            words.get(end).and_then(|word| word.span.as_ref()),
            self.delivered_through,
        ) {
            (Some(span), Some(through)) => span.start + margin >= through,
            _ => true,
        }
    }

    /// A decode that hears several words fewer than the last one did
    /// dropped part of its window. It stays out of the record: settling on
    /// it would cut audio it never heard.
    fn dropped_window(&self, current: &[Word]) -> bool {
        let lost = self.candidate.len().saturating_sub(current.len());
        if lost > TOLERATED_LOSS {
            tracing::debug!(
                heard = self.candidate.len(),
                current = current.len(),
                "decode dropped part of its window"
            );
        }
        lost > TOLERATED_LOSS
    }

    fn deliver(&mut self, range: std::ops::Range<usize>) -> Option<TranscriptSegment> {
        if range.is_empty() {
            return None;
        }
        let start = range.start;
        let segment = segment_of(&self.candidate[range.clone()])?;
        let at_cut = self.lookback.take().and_then(|cut| cut.boundary_at_cut);
        let before = self
            .boundary_before(&self.candidate, start)
            .or(at_cut)
            .unwrap_or_default();
        if before == HeardBoundary::GoesOn
            && let Some(last) = self.delivered.last_mut()
        {
            last.text.truncate(without_closing_mark(&last.text).len());
        }
        let words = &self.candidate[range];
        self.delivered_through = ends_at(words, self.delivered_through);
        self.delivered.extend_from_slice(words);
        Some(segment.with_boundary_before(before))
    }

    /// How the decode wrote the word before `at`. Its mark stays only when
    /// the words before `at` are the buffer's delivered words, in place, so
    /// the marked word sits where the last one delivered does. `None` when
    /// `at` opens `words`.
    fn boundary_before(&self, words: &[Word], at: usize) -> Option<HeardBoundary> {
        let boundary = HeardBoundary::after(&words[at.checked_sub(1)?].text);
        if boundary == HeardBoundary::GoesOn {
            return Some(boundary);
        }
        let own = &self.delivered[self.carried..];
        let in_place = own.len() == at
            && own.iter().zip(words).all(|(delivered, heard)| {
                spoken_chars(&delivered.text).eq(spoken_chars(&heard.text))
            });
        Some(if in_place {
            boundary
        } else {
            boundary.unmarked()
        })
    }

    fn tail_range(&self, skipped: Option<u64>) -> std::ops::Range<usize> {
        let words = &self.candidate;
        let undelivered = self
            .repeated(words, 1)
            .unwrap_or(words.len())
            .max(self.emitted);
        let through = match skipped {
            Some(at) => heard_before(words, at).max(undelivered),
            None => words.len(),
        };
        undelivered..through
    }

    fn preview(&self) -> String {
        self.candidate[self.tail_range(None)]
            .iter()
            .map(|word| word.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Delivers the words no second decode confirmed — up to `skipped`,
    /// where speech the decode missed begins, when there is such a place.
    fn take_tail(&mut self, skipped: Option<u64>) -> Option<TranscriptSegment> {
        let range = self.tail_range(skipped);
        self.emitted = range.end;
        self.deliver(range)
    }

    /// [`Self::take_tail`] of only the first `count` waiting words.
    fn take_said_again(&mut self, count: usize, at: u64) -> Option<TranscriptSegment> {
        let said = self.emitted + count;
        self.candidate.truncate(said);
        self.take_tail(Some(at))
    }
}

/// The opening words of a decode that say delivered words again.
struct Again {
    words: usize,
    /// Each delivered word said again, with the decode word saying it.
    pairs: Vec<(usize, usize)>,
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
}

impl Word {
    fn new(text: impl Into<String>, span: Option<std::ops::Range<u64>>) -> Self {
        Self {
            text: text.into(),
            span,
        }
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

    /// This word, ending in the marks `word` ends in instead of its own.
    fn with_marks_of(mut self, word: &Self) -> Self {
        let unmarked = |text: &str| text.trim_end_matches(MARKS).len();
        let marks = &word.text[unmarked(&word.text)..];
        self.text = format!("{}{marks}", &self.text[..unmarked(&self.text)]);
        self
    }
}

/// One segment for a run of words. Its span is `None` when either end
/// lacks a timing, and it keeps each word's timing when every word has one.
fn segment_of(words: &[Word]) -> Option<TranscriptSegment> {
    let timed: Option<Vec<(String, std::ops::Range<u64>)>> = words
        .iter()
        .map(|word| Some((word.text.clone(), word.span.clone()?)))
        .collect();
    if let Some(timed) = timed {
        return TranscriptSegment::timed(&timed);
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
    TranscriptSegment::spanned(&texts, span)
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

/// How many opening words of `words` say `delivered`. Each word says one
/// delivered word, however reworded, or several it runs together, as `API`
/// says "A P I". `None` when `words` end first.
fn said_through(delivered: &[Word], words: &[Word]) -> Option<usize> {
    let mut was = 0;
    for (said, word) in words.iter().enumerate() {
        if was >= delivered.len() {
            return Some(said);
        }
        let parts: Vec<SpokenParts> = delivered[was..]
            .iter()
            .map(|word| SpokenParts::of(&word.text))
            .collect();
        was += SpokenParts::of(&word.text).said_in(&parts).unwrap_or(1);
    }
    (was >= delivered.len()).then_some(words.len())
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

fn log_step(
    decoded: u64,
    decode_ms: Option<u128>,
    behind: u64,
    heard: usize,
    skipped: Option<u64>,
    released: [Option<&TranscriptSegment>; 2],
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
            .flatten()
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

/// How many leading words end before `at`. Untimed words count as heard.
fn heard_before(words: &[Word], at: u64) -> usize {
    words
        .iter()
        .take_while(|word| word.span.as_ref().is_none_or(|span| span.end <= at))
        .count()
}

/// Where delivered words leave the delivered end: the last word's, when it
/// is timed and later than `before`; unknown once an untimed word goes out.
fn ends_at(words: &[Word], before: Option<u64>) -> Option<u64> {
    let Some(last) = words.last() else {
        return before;
    };
    last.span
        .as_ref()
        .map(|span| span.end.max(before.unwrap_or(0)))
}
