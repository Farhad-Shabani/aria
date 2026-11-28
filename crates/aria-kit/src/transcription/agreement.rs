//! Committing a transcript prefix only when two successive decodes of a
//! growing buffer agree on it (LocalAgreement-2).

use std::time::Duration;

use crate::audio::{RecordingReader, canonical_duration, canonical_samples};
use crate::cancel::CancelToken;
use crate::primitives::error_chain;

use super::layer::SpokenParts;
use super::sentences::ends_sentence;
use super::{
    ChunkStep, Hypothesis, SILENCE_FLOOR, Transcript, TranscriptSegment, TranscriptUpdate,
    TranscriptionError, check_cancelled,
};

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
/// A pause must run this many frames before a cut trusts it: about 416 ms,
/// longer than a stop closure.
const TRIM_SILENCE_FRAMES: usize = 13;
/// A frame counts as quiet at or under this fraction of the buffer's loudest
/// frame. In a noisy room nothing falls under it and every trim becomes a
/// cap-forced cut.
const TRIM_QUIET_FRACTION: f32 = 0.05;
/// Heard words a decode may lose and still count as a revision rather than
/// a dropped window.
const TOLERATED_LOSS: usize = 2;
/// Frames a word's timing reaches either side of itself. Timings are coarse,
/// and a word's edges blur into its neighbours.
const HEARD_MARGIN_FRAMES: usize = 3;
/// Speech frames in a row that no word covers before the buffer counts as
/// skipped speech: about half a second, longer than a cough or a breath.
const UNHEARD_SPEECH_FRAMES: usize = 16;
/// A buffer's quietest tenth of frames is its room noise. The single
/// quietest frame could be a dropout.
const NOISE_FRAME_DIVISOR: usize = 10;
/// The margin over room noise a speech frame needs: 6 dB.
const SPEECH_OVER_NOISE: f32 = 4.0;
/// Frames in a row over a pause that break it from under the floor: about
/// 96 ms, longer than a key click.
const PAUSE_BREAK_FRAMES: usize = 3;
/// No frame this quiet is speech, however quiet the pause it follows:
/// -60 dBFS, under any distant voice and over a muted stream's dither.
const QUIETEST_SPEECH: f32 = 1e-6;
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
/// Eight words in under a second are too many to be speech: the decode
/// invented them.
const CRAMMED_WORDS: usize = 8;

const RESTORE_ANCHOR_WORDS: usize = 4;
const RESTORE_MIN_MISSING_WORDS: usize = 3;
const RESTORE_TIMING_TOLERANCE_SAMPLES: u64 = canonical_samples(Duration::from_millis(240));
const RESTORE_MARGIN_SAMPLES: u64 = canonical_samples(Duration::from_millis(96));
/// Audio before a cut, decoded again with the buffer. Alone, a buffer
/// always opens a new sentence.
const LOOKBACK_SAMPLES: u64 = canonical_samples(Duration::from_secs(3));

/// A cut the decodes still reach back past.
#[derive(Default)]
struct Lookback {
    /// How the latest decode wrote the last word before the cut.
    sentence_ended_at_cut: Option<bool>,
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
    /// Where reading starts. No audio before it was ever read, so a
    /// lookback never reaches behind it.
    read_from: u64,
    /// Stream position the buffer opens at. Moves only on a trim.
    buffer_start: u64,
    /// Stream position the last decode reached.
    decoded_end: u64,
    /// The loudest frame of the pause the buffer opened in. While nothing
    /// since has broken that pause, its decode is ignored.
    pause_level: Option<f32>,
    agreement: Agreement,
    transcript: Vec<String>,
    /// A segment waiting for the next call, so a step carries one segment
    /// even when a trim or an ending produces two.
    pending_segment: Option<TranscriptSegment>,
    pending_preview: Option<(String, std::ops::Range<u64>)>,
    finished: bool,
    lookback: Option<Lookback>,
    /// The engine times no words, so a lookback can't be split off. Every
    /// buffer from here on decodes alone.
    untimed: bool,
}

impl AgreementState {
    pub(super) fn new(cadence: Cadence) -> Self {
        Self {
            cadence,
            read_from: 0,
            buffer_start: 0,
            decoded_end: 0,
            pause_level: None,
            agreement: Agreement::default(),
            transcript: Vec::new(),
            pending_segment: None,
            pending_preview: None,
            finished: false,
            lookback: None,
            untimed: false,
        }
    }

    /// Starts the buffer at `at` rather than at the recording's start. Only
    /// a state that has decoded nothing is asked to.
    pub(super) fn skip_before(&mut self, at: u64) {
        self.read_from = at;
        self.buffer_start = at;
        self.decoded_end = at;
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
            .agreement
            .waiting()
            .iter()
            .filter_map(|word| word.span.as_ref())
            .map(|span| span.start);
        waiting.chain(pending).fold(self.lookback_from(), u64::min)
    }

    /// Where a lookback starts. The buffer's opening when the engine times
    /// no words.
    fn lookback_from(&self) -> u64 {
        self.lookback_before(self.buffer_start)
    }

    fn lookback_before(&self, cut: u64) -> u64 {
        if self.untimed {
            cut
        } else {
            cut.saturating_sub(LOOKBACK_SAMPLES).max(self.read_from)
        }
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

    pub(super) fn next_with(
        &mut self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
        previews: bool,
        mut decode: impl FnMut(&[f32]) -> Result<Hypothesis, TranscriptionError>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        if previews {
            check_cancelled(cancel)?;
        }
        if let Some(segment) = self.pending_segment.take() {
            return Ok(Some(ChunkStep {
                update: Some(TranscriptUpdate::Finalized(segment)),
                transcript: None,
            }));
        }
        if let Some((text, source_window)) = self.pending_preview.take()
            && previews
        {
            return Ok(Some(ChunkStep {
                update: Some(TranscriptUpdate::Provisional {
                    text,
                    source_window: Some(source_window),
                }),
                transcript: None,
            }));
        }
        if self.finished {
            return Ok(None);
        }
        loop {
            let step = match self.await_stride(recording, cancel)? {
                Some(available) => self.step(recording, available, cancel, &mut decode)?,
                None => self.finish_after(None)?,
            };
            // Every stride's provisional text goes out, changed or not. The caller
            // decides what is worth showing.
            if previews {
                let text = self.agreement.preview();
                let source_window = self.buffer_start..self.decoded_end;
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
                    return Ok(Some(step));
                }
            }
            if step.is_some() {
                return Ok(step);
            }
        }
    }

    /// Waits for one more stride of audio and returns where capture now
    /// ends. `None` when nothing new arrived and capture is over: what
    /// remains is the tail.
    fn await_stride(
        &self,
        recording: &mut RecordingReader,
        cancel: &CancelToken,
    ) -> Result<Option<u64>, TranscriptionError> {
        check_cancelled(cancel)?;
        recording
            .fill_through(self.decoded_end + self.cadence.stride_samples as u64)
            .map_err(TranscriptionError::Capture)?;
        check_cancelled(cancel)?;
        // The cap bounds a decode that fell behind capture; without it a
        // finished recording decodes as one window.
        let buffer_end = self.buffer_start + self.cadence.max_buffer_samples as u64;
        let available = recording.held_to().min(buffer_end);
        if available == self.decoded_end && recording.reached_end() {
            return Ok(None);
        }
        Ok(Some(available))
    }

    /// One decode of the buffer up to `available`. `None` when it delivered
    /// nothing and capture goes on, so the caller waits for the next stride.
    fn step(
        &mut self,
        recording: &RecordingReader,
        available: u64,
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
        // The decode opens on the lookback until the buffer has delivered
        // its first words.
        let decode_from = if self.lookback.is_some() {
            self.lookback_from()
        } else {
            self.buffer_start
        };
        // The width this step handed the model, read before the trim moves
        // the buffer on.
        let decoded = available - decode_from;

        let buffer = recording.span(self.buffer_start..available);
        let (hypothesis, decode_ms) = timed(|| decode(recording.span(decode_from..available)));
        let hypothesis = hypothesis?;
        check_cancelled(cancel)?;
        if hypothesis.words().is_empty() && !hypothesis.as_str().trim().is_empty() {
            self.untimed = true;
        }
        let loudness = Loudness::of(buffer);
        let heard = self.hear(&hypothesis, &loudness, decode_from);
        let heard_count = heard.len();
        let skipped = self.skipped_speech(&loudness, &heard);
        let (confirmed, standing) = self.agreement.agree(heard, skipped);
        let confirmed = self.commit(confirmed);
        // Relative to this decode's window, so it is read before the trim
        // moves the window on.
        let skipped = skipped.map(|at| at - self.buffer_start);
        let step = if recording.reached_end() && available == recording.held_to() {
            self.finish_after(confirmed)?
        } else {
            let tail = self.trim_when_due(&loudness, available, standing);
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
            skipped,
            [released, self.pending_segment.as_ref()],
            standing == Standing::Settled,
        );
        Ok(step)
    }

    /// The decode's words at their stream positions, untimed when timings
    /// do not align. A lookback decode keeps only the buffer's own words,
    /// and reads the cut from the one before them. Empty when none can go
    /// out.
    fn hear(&mut self, hypothesis: &Hypothesis, loudness: &Loudness, from: u64) -> Vec<Word> {
        let pause_end = if let Some(level) = self.pause_level {
            let Some(offset) = loudness.end_of_pause(level) else {
                tracing::debug!("buffer holds only the pause; decode ignored");
                return Vec::new();
            };
            Some(self.buffer_start + offset as u64)
        } else {
            None
        };
        let mut words = self.words_of(hypothesis, from);
        if let Some(lookback) = &mut self.lookback
            && from < self.buffer_start
        {
            if words.iter().any(|word| word.span.is_none()) {
                tracing::debug!("lookback decode has an untimed word; buffers decode alone");
                self.untimed = true;
                self.lookback = None;
                return Vec::new();
            }
            // The delivered words place the split when the decode says
            // them again. Otherwise only its timings are left.
            let again = self
                .agreement
                .delivered_again(&words, Some(LookbackWindow { from, pause_end }));
            if let Some(again) = &again {
                self.agreement.remember(again, &words);
            }
            let by_text = again.map(|again| again.words);
            let buffer_words = by_text.unwrap_or_else(|| {
                words
                    .iter()
                    .position(|word| {
                        word.span
                            .as_ref()
                            .is_some_and(|span| span.start >= self.buffer_start)
                    })
                    .unwrap_or(words.len())
            });
            tracing::debug!(
                by_text = by_text.is_some(),
                before = buffer_words,
                "lookback split"
            );
            let mut heard_before = words.drain(..buffer_words);
            lookback.sentence_ended_at_cut = heard_before
                .next_back()
                .map(|word| ends_sentence(&word.text));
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
            .map(|text| Word {
                text: (*text).to_owned(),
                span: spans.as_mut().and_then(Iterator::next),
            })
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
            .map(|word| super::bounded_span(word.span_from(from)?, self.decoded_end))
            .collect();
        spans
            .inspect_err(|error| {
                tracing::debug!(error = %error_chain(error), "decode timings are impossible; heard untimed");
            })
            .ok()
    }

    /// A segment carries its own reading of the boundary before it, or the
    /// lookback's reading of the cut.
    fn commit(&mut self, segment: Option<TranscriptSegment>) -> Option<TranscriptSegment> {
        let mut segment = segment.map(|segment| {
            let at_cut = self
                .lookback
                .take()
                .and_then(|lookback| lookback.sentence_ended_at_cut);
            let ended_before = segment.sentence_ended_before().or(at_cut);
            segment.with_sentence_ended_before(ended_before)
        });
        if let Some(segment) = &mut segment {
            // A word kept from a lookback decode may open before the buffer.
            let from = segment
                .span()
                .map_or(self.buffer_start, |span| span.start.min(self.buffer_start));
            segment.source_window = Some(from..self.decoded_end);
            self.transcript.push(segment.as_str().to_owned());
        }
        segment
    }

    /// Returns the tail a cap cut delivers unconfirmed.
    fn trim_when_due(
        &mut self,
        loudness: &Loudness,
        available: u64,
        standing: Standing,
    ) -> Option<TranscriptSegment> {
        let pause = match standing {
            Standing::Ignored => None,
            Standing::Current => self.pause_past_delivered(loudness),
            // A further stride added no words: a pause, or a word the model
            // holds back until it hears its end. Without a delivered word to
            // place the pause, only a pause the buffer ends in tells them
            // apart. Nothing waits to carry past it.
            Standing::Settled => self
                .pause_past_delivered(loudness)
                .or_else(|| loudness.trailing_pause()),
        };
        if let Some(pause) = pause {
            let cut = self.buffer_start + pause.at as u64;
            let agreement = self
                .agreement
                .next_buffer_past_pause(cut, self.lookback_before(cut));
            return self.trim(cut, agreement, None, Some(pause.level));
        }
        if available - self.buffer_start >= self.cadence.max_buffer_samples as u64 {
            return self.cap_cut(loudness, available);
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
            .agreement
            .delivered
            .last()?
            .span
            .as_ref()
            .filter(|span| span.start >= self.buffer_start)?;
        let until = match self.agreement.waiting().first() {
            Some(word) => word.span.as_ref()?.start,
            None => self.decoded_end,
        };
        if until < last.end {
            return None;
        }
        let frame = |at: u64| (at - self.buffer_start) as usize / TRIM_FRAME_SAMPLES;
        let past = (last.end - self.buffer_start).div_ceil(TRIM_FRAME_SAMPLES as u64);
        loudness.pause_after(frame(last.start)..past as usize, frame(until))
    }

    /// The buffer must go whether or not the speaker paused. The unconfirmed
    /// tail goes out, and the cut lands a little before the last delivered
    /// word or the skipped speech, whichever comes first. A later cut would
    /// lose short words the model missed in between. Without timings the cut
    /// lands at the end: an earlier one would re-decode words just typed.
    /// Skipped speech too near the opening to cut before is ignored, or the
    /// words heard after it would be lost.
    fn cap_cut(&mut self, loudness: &Loudness, available: u64) -> Option<TranscriptSegment> {
        let skipped = self
            .skipped_speech(loudness, &self.agreement.candidate)
            .filter(|&at| at.saturating_sub(CUT_OVERLAP_SAMPLES) > self.buffer_start);
        let tail = self.agreement.take_tail(skipped);
        let tail = self.commit(tail);
        let cut = [self.agreement.delivered_through, skipped]
            .into_iter()
            .flatten()
            .map(|through| through.saturating_sub(CUT_OVERLAP_SAMPLES))
            .filter(|&through| through > self.buffer_start)
            .min()
            .map_or(available, |through| through.min(available));
        // A pause nobody has broken since the last pause cut is still the
        // same pause, cap or no cap. Its level follows the room, so noise
        // that creeps up over many caps stays the pause.
        let pause_level = self
            .pause_level
            .filter(|&level| loudness.end_of_pause(level).is_none())
            .map(|level| level.max(loudness.loudest));
        let agreement = self.agreement.next_buffer(cut, self.lookback_before(cut));
        self.trim(cut, agreement, tail, pause_level)
    }

    /// Where speech the model skipped begins, past what was delivered: the
    /// first stretch of speech no word of `heard` covers. Nothing within a
    /// stride of the opening counts, or a buffer the model keeps skipping
    /// the start of would never move on. A buffer that opened in a pause
    /// starts on no sound, so all its speech counts, or the words after a
    /// skipped first word would go out ahead of it.
    fn skipped_speech(&self, loudness: &Loudness, heard: &[Word]) -> Option<u64> {
        let opening = match self.pause_level {
            Some(_) => self.buffer_start,
            None => self.buffer_start + self.cadence.stride_samples as u64,
        };
        let from = self
            .agreement
            .delivered_through
            .unwrap_or(self.buffer_start)
            .max(opening);
        loudness.unheard_speech(self.buffer_start, heard, from)
    }

    fn trim(
        &mut self,
        cut: u64,
        agreement: Agreement,
        tail: Option<TranscriptSegment>,
        pause_level: Option<f32>,
    ) -> Option<TranscriptSegment> {
        self.buffer_start = cut;
        self.pause_level = pause_level;
        self.lookback = Some(Lookback::default());
        self.agreement = agreement;
        tail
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

    /// Delivers whatever was never confirmed by a second decode, plus the
    /// final transcript. Reading the decode in force means a last decode
    /// that returned empty still delivers the tail from the last good one.
    fn finish_after(
        &mut self,
        committed: Option<TranscriptSegment>,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        let tail = self.agreement.take_tail(None);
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
    /// the latest decode that said it again, and the capitals of one that
    /// wrote it all in capitals.
    delivered: Vec<Word>,
    /// How many of `delivered` went out before the buffer's cut.
    carried: usize,
    /// Stream position the buffer opens at.
    opening: u64,
    /// Where the last delivered word's audio ends. `None` until a timed
    /// word is delivered, and again once an untimed one is: its end is
    /// unknown, and a cut before it would deliver it twice.
    delivered_through: Option<u64>,
}

impl Agreement {
    /// The agreement for the buffer after this one. It keeps the delivered
    /// words a decode from `lookback` may hear again, never fewer than
    /// `CARRIED_WORDS`.
    fn next_buffer(&mut self, opening: u64, lookback: u64) -> Self {
        let heard_again = self
            .delivered
            .iter()
            .rposition(|word| word.span.as_ref().is_none_or(|span| span.end <= lookback))
            .map_or(0, |before| before + 1);
        let kept = heard_again.min(self.delivered.len().saturating_sub(CARRIED_WORDS));
        let delivered = self.delivered.split_off(kept);
        Self {
            carried: delivered.len(),
            opening,
            delivered,
            delivered_through: self.delivered_through,
            ..Self::default()
        }
    }

    /// [`Self::next_buffer`], also keeping the words heard past the pause,
    /// so the next decode confirms them rather than hearing them afresh.
    fn next_buffer_past_pause(&mut self, opening: u64, lookback: u64) -> Self {
        let waiting = self.waiting().to_vec();
        Self {
            candidate: waiting,
            ..self.next_buffer(opening, lookback)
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
                    .rposition(|word| {
                        word.span
                            .as_ref()
                            .is_none_or(|span| span.end <= self.opening)
                    })
                    .map_or(0, |before| before + 1);
                (first, false)
            }
        };
        let expected = &self.delivered[first..];
        if expected.is_empty() {
            return None;
        }
        let cut = lookback.map(|_| self.opening);
        let opening = Opening::of(expected, clipped, self.waiting(), words, cut);
        if let Some(window) = lookback
            && let Some(span) = opening
                .pairs
                .first()
                .and_then(|&(_, said)| words[said].span.as_ref())
            && span.start >= self.opening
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
                                .is_some_and(|span| span.start >= self.opening)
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
            let (word, heard) = (&mut self.delivered[delivered], &words[said]);
            word.adopt_capitals(heard);
            let Some(span) = &heard.span else {
                continue;
            };
            word.span = Some(span.clone());
            if delivered + 1 == self.delivered.len() {
                self.delivered_through = Some(span.end);
            }
        }
    }

    /// The latest decode's words still waiting for a second decode.
    fn waiting(&self) -> &[Word] {
        &self.candidate[self.emitted.min(self.candidate.len())..]
    }

    /// Takes one decode. Returns the words it newly agrees on with the last
    /// one, and how the decode stands.
    ///
    /// With `skipped`, where speech the decode skipped begins, only the
    /// words before it go out: the ones past it would leave a hole behind.
    fn agree(
        &mut self,
        mut current: Vec<Word>,
        skipped: Option<u64>,
    ) -> (Option<TranscriptSegment>, Standing) {
        // An empty decode — a dropped window, or one `hear` threw out —
        // leaves the last good decode in force, so the emptiness does not
        // stall the steps after it.
        if current.is_empty() {
            return (None, Standing::Ignored);
        }
        self.split_merged(&mut current);
        let retained_prefix_len = self.missing_prefix_len(&current);
        if let Some(count) = retained_prefix_len {
            let mut retained = self.candidate[..count].to_vec();
            retained.append(&mut current);
            current = retained;
        }
        if self.dropped_window(&current) {
            return (None, Standing::Ignored);
        }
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
        let confirmed = if deliverable > start {
            self.deliver(&current[start..deliverable], ended_before(&current, start))
        } else {
            None
        };
        self.emitted = deliverable.max(emitted);
        // A decode placed by timing alone has not agreed with anything yet.
        let settled = !recovered
            && agreed == current.len()
            && current.len() == self.candidate.len()
            && skipped.is_none();
        self.candidate = current;
        let standing = if settled {
            Standing::Settled
        } else {
            Standing::Current
        };
        (confirmed, standing)
    }

    /// Splits a decode word that runs the last delivered word together
    /// with waiting words back into those words. Merged, it counts as the
    /// delivered word said again, so the waiting words never go out.
    fn split_merged(&self, current: &mut Vec<Word>) {
        let (Some(last), waiting) = (self.delivered.last(), self.waiting()) else {
            return;
        };
        let run: Vec<Word> = std::iter::once(last).chain(waiting).cloned().collect();
        let unmerged = current
            .iter()
            .enumerate()
            .find_map(|(at, word)| Some((at, unmerge(word, &run)?)));
        if let Some((at, words)) = unmerged {
            current.splice(at..=at, words);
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

    /// How many opening words of `words` were delivered already, going by
    /// the last delivered words: a run of them found in the opening, as
    /// long a run as possible, as late in the delivered words as possible.
    /// Everything before the run went out earlier, and so did whatever
    /// delivered words follow it, however the decode now hears them. Runs
    /// shorter than `least` do not count. Zero when none turn up: the
    /// decode opened past them. `None` when the decode ends before the
    /// delivered words do.
    fn repeated(&self, words: &[Word], least: usize) -> Option<usize> {
        let carried = &self.delivered[self.delivered.len().saturating_sub(CARRIED_WORDS)..];
        for count in (least..=carried.len().min(words.len())).rev() {
            for at in (0..=carried.len() - count).rev() {
                let rest = carried.len() - at - count;
                if let Some(end) = self.opening_run(&carried[at..at + count], rest, words) {
                    return (end + rest <= words.len()).then_some(end + rest);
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

    /// Hands `words` over, and remembers them. `ended_before` is how the
    /// decode heard the word before them.
    fn deliver(&mut self, words: &[Word], ended_before: Option<bool>) -> Option<TranscriptSegment> {
        self.delivered_through = ends_at(words, self.delivered_through);
        self.delivered.extend_from_slice(words);
        segment_of(words).map(|segment| segment.with_sentence_ended_before(ended_before))
    }

    fn tail_range(&self, skipped: Option<u64>) -> std::ops::Range<usize> {
        let undelivered = self
            .repeated(&self.candidate, 1)
            .unwrap_or(self.candidate.len())
            .max(self.emitted.min(self.candidate.len()));
        let through = match skipped {
            Some(at) => heard_before(&self.candidate, at).max(undelivered),
            None => self.candidate.len(),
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
        let ended_before = ended_before(&self.candidate, range.start);
        let tail: Vec<Word> = self.candidate.drain(range).collect();
        self.deliver(&tail, ended_before)
    }
}

/// The opening words of a decode that say delivered words again.
struct Again {
    words: usize,
    /// Each delivered word said again, with the decode word saying it.
    pairs: Vec<(usize, usize)>,
}

/// How a decode opens with words it was expected to say again.
struct Opening {
    words: usize,
    /// How many words differ between those and the expected ones.
    revised: usize,
    /// Each expected word said again, with the decode word saying it.
    pairs: Vec<(usize, usize)>,
    /// `unlike_next[at]`: how many words differ between `next` and the
    /// opening of the decode from word `at`. Decode words past it are free.
    unlike_next: Vec<usize>,
}

impl Opening {
    /// Lines `decode` up with `expected`, in order, so the fewest words
    /// differ. A `clipped` first word may be missing at no cost, and so may
    /// the decode words its end was heard as ([`ClippedEnd`]). A timed
    /// word doesn't differ from timed words that spell it out over its
    /// audio, as `2-step` and "two dash step", nor `1` from "one".
    ///
    /// Ties go first to the new words closest to `next`, which tell a
    /// reworded last word from a new one. Then to the fewest new words
    /// ending before `cut`, since everything before a cut was delivered. Then to paired words
    /// that share audio, give or take a word's drifting edges. Then to the
    /// fewest words taken as spelled out. Last, to more words said again,
    /// since the decode heard that audio.
    fn of(
        expected: &[Word],
        clipped: bool,
        next: &[Word],
        decode: &[Word],
        cut: Option<u64>,
    ) -> Self {
        let line = LineUp::new(expected, decode);
        let LineUp {
            said, spellings, ..
        } = &line;
        let (rows, columns) = (expected.len(), decode.len());
        let next_spoken = spoken_texts(next);
        let after = unlike_next(next_spoken.len(), columns, |row, at| {
            next_spoken[row] != said[at]
        });
        let fragments = clipped
            .then(|| ClippedEnd::find(&line, next))
            .flatten()
            .map(|clip| clip.fragments);
        // early[at]: how many decode words from `at` on end before the cut.
        let mut early = vec![0_usize; columns + 1];
        for at in (0..columns).rev() {
            let before_cut = decode[at]
                .span
                .as_ref()
                .zip(cut)
                .is_some_and(|(span, cut)| span.end <= cut);
            early[at] = early[at + 1] + usize::from(before_cut);
        }

        // What one more step of a line-up adds: words that differ, then
        // paired words timed apart, then words taken as spelled
        // out. A speaker may spell a word out right after saying it.
        let unpaired = [1, 0, 0];
        let spelled = [0, 0, 1];
        let paired = |row: usize, column: usize| {
            [
                usize::from(!spellings.same[row][column]),
                usize::from(expected[row].lies_apart_from(&decode[column])),
                0,
            ]
        };
        let add = |cost: [usize; 3], step: [usize; 3]| {
            [cost[0] + step[0], cost[1] + step[1], cost[2] + step[2]]
        };

        // cost[row][column]: the cheapest line-up of the first `row`
        // expected words with the first `column` decode words.
        let mut cost = vec![vec![[0_usize; 3]; columns + 1]; rows + 1];
        for column in 1..=columns {
            cost[0][column] = add(cost[0][column - 1], unpaired);
        }
        for row in 1..=rows {
            for column in 0..=columns {
                let mut best = add(cost[row - 1][column], unpaired);
                if column > 0 {
                    best = best
                        .min(add(cost[row - 1][column - 1], paired(row - 1, column - 1)))
                        .min(add(cost[row][column - 1], unpaired));
                }
                if row == 1 && clipped {
                    best = best.min(cost[0][column]);
                    if fragments == Some(column) {
                        best = [0; 3];
                    }
                }
                if let count @ 1.. = spellings.split[row - 1][column] {
                    best = best.min(add(cost[row - 1][column - count], spelled));
                }
                if column > 0
                    && let count @ 1.. = spellings.joined[column - 1][row]
                {
                    best = best.min(add(cost[row - count][column - 1], spelled));
                }
                cost[row][column] = best;
            }
        }
        let words = (0..=columns)
            .min_by_key(|&column| {
                let [revised, apart, spellings] = cost[rows][column];
                (
                    revised,
                    after[column],
                    early[column],
                    apart,
                    spellings,
                    std::cmp::Reverse(column),
                )
            })
            .unwrap_or(0);

        let mut pairs = Vec::new();
        let (mut row, mut column) = (rows, words);
        while row > 0 {
            let here = cost[row][column];
            if column > 0 && here == add(cost[row - 1][column - 1], paired(row - 1, column - 1)) {
                row -= 1;
                column -= 1;
                pairs.push((row, column));
            } else if row == 1 && clipped && (here == cost[0][column] || fragments == Some(column))
            {
                break;
            } else if let count @ 1.. = spellings.split[row - 1][column]
                && here == add(cost[row - 1][column - count], spelled)
            {
                row -= 1;
                column -= count;
                pairs.push((row, column));
            } else if column > 0
                && let count @ 1.. = spellings.joined[column - 1][row]
                && here == add(cost[row - count][column - 1], spelled)
            {
                row -= count;
                column -= 1;
                pairs.push((row, column));
            } else if here == add(cost[row - 1][column], unpaired) {
                row -= 1;
            } else {
                column -= 1;
            }
        }
        pairs.reverse();
        Self {
            words,
            revised: cost[rows][words][0],
            pairs,
            unlike_next: after,
        }
    }
}

struct LineUp<'a> {
    expected: &'a [Word],
    decode: &'a [Word],
    was: Vec<String>,
    said: Vec<String>,
    spellings: Spellings,
}

impl<'a> LineUp<'a> {
    fn new(expected: &'a [Word], decode: &'a [Word]) -> Self {
        let (was, said) = (spoken_texts(expected), spoken_texts(decode));
        let spellings = Spellings::of(expected, &was, decode, &said);
        Self {
            expected,
            decode,
            was,
            said,
            spellings,
        }
    }
}

/// The opening decode words that say the end of a clipped first expected
/// word, as "E F" for the end of `PDF`, and the run after them that says
/// every later expected word again.
#[derive(Clone, Copy)]
struct ClippedEnd {
    fragments: usize,
    /// Where the run after them ends.
    end: usize,
}

impl ClippedEnd {
    /// A reading of a decode as a clipped word's end, then every later
    /// expected word said again. Its fragments lie within drift of the
    /// clipped word's audio, and every run that fits must end in one place.
    ///
    /// No reading stands when `waiting` matches the decode better before
    /// the run's end than from it. Fragments cost nothing, so they would
    /// outrank waiting words the decode confirms.
    fn find(line: &LineUp<'_>, waiting: &[Word]) -> Option<Self> {
        let (rows, columns) = (line.expected.len(), line.decode.len());
        if rows < 2 {
            return None;
        }
        let inside = line
            .decode
            .iter()
            .take_while(|said| said.span.is_some() && !line.expected[0].lies_apart_from(said))
            .count();
        let fits: Vec<Self> = (0..columns.min(inside + 1))
            .flat_map(|fragments| {
                Self::ends(line, fragments)
                    .into_iter()
                    .map(move |end| Self { fragments, end })
            })
            .collect();
        // Runs from several starts may say the same words, as "forward
        // slash" and "slash" both say `slash`. The earliest says the most.
        let &first = fits.first()?;
        let fit = fits
            .iter()
            .all(|fit| fit.end == first.end)
            .then_some(first)?;
        (!fit.costs_waiting(line, waiting)).then_some(fit)
    }

    /// The end of each run of decode words from `start` that says every
    /// expected word after the first.
    fn ends(line: &LineUp<'_>, start: usize) -> Vec<usize> {
        let (rows, columns) = (line.expected.len(), line.decode.len());
        // reach[row][column]: decode words from `start` to `column` say
        // expected words from the second to `row`.
        let mut reach = vec![vec![false; columns + 1]; rows + 1];
        reach[1][start] = true;
        for row in 1..rows {
            for column in start..columns {
                if reach[row][column] {
                    for (to_row, to_column) in Self::steps(line, row, column) {
                        reach[to_row][to_column] = true;
                    }
                }
            }
        }
        (start..=columns).filter(|&end| reach[rows][end]).collect()
    }

    /// Where a run saying expected words goes on from expected word `row`
    /// and decode word `column`: one word for one, decode words spelling
    /// it out, or one decode word saying several. Each pair must share more
    /// audio than their edges drift, and a word that is all punctuation
    /// says nothing.
    fn steps(line: &LineUp<'_>, row: usize, column: usize) -> Vec<(usize, usize)> {
        let (was, said) = (&line.expected[row], &line.decode[column]);
        let mut steps = Vec::new();
        if !line.was[row].is_empty()
            && !line.said[column].is_empty()
            && line.spellings.same[row][column]
            && was.overlaps_past_drift(said)
        {
            steps.push((row + 1, column + 1));
        }
        for (end, &count) in line.spellings.split[row]
            .iter()
            .enumerate()
            .skip(column + 2)
        {
            if count == end - column
                && line.decode[column..end]
                    .iter()
                    .all(|said| was.overlaps_past_drift(said))
            {
                steps.push((row + 1, end));
            }
        }
        for (through, &count) in line.spellings.joined[column]
            .iter()
            .enumerate()
            .skip(row + 2)
        {
            if count == through - row
                && line.expected[row..through]
                    .iter()
                    .all(|was| was.overlaps_past_drift(said))
            {
                steps.push((through, column + 1));
            }
        }
        steps
    }

    /// Whether `waiting` matches the decode better from some word before
    /// the run's end than from its end. `1` and "one" count as one word
    /// here, as they do for delivered words.
    fn costs_waiting(&self, line: &LineUp<'_>, waiting: &[Word]) -> bool {
        let spoken = spoken_texts(waiting);
        let same = Spellings::of(waiting, &spoken, line.decode, &line.said).same;
        let unlike = unlike_next(spoken.len(), line.decode.len(), |row, at| !same[row][at]);
        unlike[..self.end]
            .iter()
            .any(|&before| before < unlike[self.end])
    }
}

/// Which words of a decode say which expected words, other than one to
/// one by text.
struct Spellings {
    /// `same[row][column]`: the two words are one word written two ways,
    /// as "one" and `1`.
    same: Vec<Vec<bool>>,
    /// `split[row][column]`: how many decode words ending before `column`
    /// say expected word `row`. Zero when none do.
    split: Vec<Vec<usize>>,
    /// `joined[column][row]`: how many expected words ending before `row`
    /// decode word `column` says. Zero when none do.
    joined: Vec<Vec<usize>>,
}

impl Spellings {
    /// `was` and `said` are the spoken text of `expected` and `decode`.
    fn of(expected: &[Word], was: &[String], decode: &[Word], said: &[String]) -> Self {
        let parts_of = |words: &[Word]| -> Vec<SpokenParts> {
            words
                .iter()
                .map(|word| SpokenParts::of(&word.text))
                .collect()
        };
        let (was_parts, said_parts) = (parts_of(expected), parts_of(decode));
        let (rows, columns) = (expected.len(), decode.len());
        let mut same = vec![vec![false; columns]; rows];
        let mut split = vec![vec![0_usize; columns + 1]; rows];
        let mut joined = vec![vec![0_usize; rows + 1]; columns];
        for row in 0..rows {
            for column in 0..columns {
                let said_in = was_parts[row].said_in(&said_parts[column..]);
                same[row][column] = was[row] == said[column] || said_in == Some(1);
                let several = |count: &usize| *count > 1;
                if let Some(count) = said_in.filter(several)
                    && shares_audio(&expected[row], &decode[column..column + count])
                {
                    // "slash" also names the `/` that "forward slash" names,
                    // so a shorter run can end where a longer one does.
                    split[row][column + count] = split[row][column + count].max(count);
                }
                if let Some(count) = says_several(
                    &decode[column],
                    &said_parts[column],
                    &expected[row..],
                    &was_parts[row..],
                ) {
                    joined[column][row + count] = count;
                }
            }
        }
        Self {
            same,
            split,
            joined,
        }
    }
}

/// How many words of `run`, from the first and more than one, `word`
/// says over their audio, as `TLDR` says "T L D R". `parts` are the
/// spoken parts of `run`.
fn says_several(
    word: &Word,
    spoken: &SpokenParts,
    run: &[Word],
    parts: &[SpokenParts],
) -> Option<usize> {
    let count = spoken.said_in(parts).filter(|&count| count > 1)?;
    shares_audio(word, &run[..count]).then_some(count)
}

/// `unlike[at]`: how many of `rows` words differ from the opening of the
/// decode from word `at`, by `differs(row, column)`. Decode words past the
/// match are free.
fn unlike_next(rows: usize, columns: usize, differs: impl Fn(usize, usize) -> bool) -> Vec<usize> {
    let mut after = vec![0_usize; columns + 1];
    for word in (0..rows).rev() {
        let mut row = vec![after[columns] + 1; columns + 1];
        for at in (0..columns).rev() {
            row[at] = (after[at + 1] + usize::from(differs(word, at)))
                .min(after[at] + 1)
                .min(row[at + 1] + 1);
        }
        after = row;
    }
    after
}

/// Marks a recognizer writes after a word.
const MARKS: [char; 6] = ['.', ',', '?', '!', ';', ':'];

/// The words of `run`, from the first, that `merged` runs together over
/// their audio, as `CI` runs together "C" and "I.". The last takes
/// `merged`'s marks, since the later decode tells where a sentence ends.
/// `None` unless it runs more than one together.
fn unmerge(merged: &Word, run: &[Word]) -> Option<Vec<Word>> {
    let parts: Vec<SpokenParts> = run.iter().map(|word| SpokenParts::of(&word.text)).collect();
    let count = says_several(merged, &SpokenParts::of(&merged.text), run, &parts)?;
    let mut words = run[..count].to_vec();
    let last = words.pop()?.with_marks_of(merged);
    words.push(last);
    Some(words)
}

fn spoken_texts(words: &[Word]) -> Vec<String> {
    words.iter().map(|word| spoken(&word.text)).collect()
}

/// Whether every word of `run` overlaps the audio of `whole`. Letters timed
/// past a typed "QA" spell a second "QA".
fn shares_audio(whole: &Word, run: &[Word]) -> bool {
    whole.span.as_ref().is_some_and(|whole| {
        run.iter().all(|word| {
            word.span
                .as_ref()
                .is_some_and(|word| word.start < whole.end && whole.start < word.end)
        })
    })
}

/// How one decode stands in the agreement.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Standing {
    /// It left the last decode in force.
    Ignored,
    /// It became the last decode.
    Current,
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
    /// How far a word's timed edges drift between decodes.
    const DRIFT: u64 = (HEARD_MARGIN_FRAMES * TRIM_FRAME_SAMPLES) as u64;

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

    /// Takes `heard`'s capitals when it writes this word in capitals.
    /// Letters said one by one spell only a word in capitals.
    fn adopt_capitals(&mut self, heard: &Self) {
        if heard.text != self.text && heard.text == self.text.to_uppercase() {
            self.text.clone_from(&heard.text);
        }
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

/// Whether the word before `at` ended a sentence. `None` when `at` opens
/// `words`.
fn ended_before(words: &[Word], at: usize) -> Option<bool> {
    at.checked_sub(1)
        .map(|before| ends_sentence(&words[before].text))
}

/// Ignores case and punctuation when comparing successive decodes.
fn spoken(word: &str) -> String {
    word.chars()
        .filter(|character| character.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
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
        last.end.saturating_sub(first.start) < canonical_samples(Duration::from_secs(1))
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

fn room_noise(squares: &[f32]) -> f32 {
    if squares.is_empty() {
        return 0.0;
    }
    let mut powers = squares.to_vec();
    let rank = powers.len() / NOISE_FRAME_DIVISOR;
    let (_, noise, _) = powers.select_nth_unstable_by(rank, f32::total_cmp);
    *noise
}

struct Pause {
    /// Where to cut, as a sample offset into the buffer.
    at: usize,
    /// The loudest frame's mean square past the cut, where the next buffer
    /// opens. The last word's fade before it doesn't count.
    level: f32,
}

/// A buffer's loudness, frame by frame, and the levels that split it into
/// quiet and speech.
struct Loudness {
    squares: Vec<f32>,
    loudest: f32,
    quiet: f32,
    /// A soft sentence after one loud word is quiet beside that word, yet
    /// still speech.
    speech: f32,
}

impl Loudness {
    fn of(buffer: &[f32]) -> Self {
        let squares: Vec<f32> = buffer
            .chunks(TRIM_FRAME_SAMPLES)
            .filter(|frame| frame.len() == TRIM_FRAME_SAMPLES)
            .map(|frame| {
                frame.iter().map(|sample| sample * sample).sum::<f32>() / TRIM_FRAME_SAMPLES as f32
            })
            .collect();
        let loudest = squares.iter().copied().fold(0.0_f32, f32::max);
        let quiet = loudest * TRIM_QUIET_FRACTION;
        // Capped at `quiet`, so every loud frame is also speech.
        let speech = (room_noise(&squares) * SPEECH_OVER_NOISE)
            .max(SILENCE_FLOOR)
            .min(quiet);
        Self {
            squares,
            loudest,
            quiet,
            speech,
        }
    }

    fn is_loud(&self, frame: usize) -> bool {
        self.squares[frame] > self.quiet
    }

    fn is_speech(&self, frame: usize) -> bool {
        self.squares[frame] > self.speech
    }

    /// The first sample of the frame that breaks the opening pause. A run
    /// above the room noise also counts when a distant voice stays below
    /// the ordinary speech floor.
    fn end_of_pause(&self, level: f32) -> Option<usize> {
        let ceiling = (level * SPEECH_OVER_NOISE).clamp(QUIETEST_SPEECH, SILENCE_FLOOR);
        let mut run = 0;
        for (frame, &power) in self.squares.iter().enumerate() {
            if power > ceiling {
                run += 1;
                if power > SILENCE_FLOOR || run == PAUSE_BREAK_FRAMES {
                    return Some((frame + 1 - run) * TRIM_FRAME_SAMPLES);
                }
            } else {
                run = 0;
            }
        }
        None
    }

    /// Where the buffer's tail opens onto a real pause, as a sample offset
    /// into the buffer. Only a pause the buffer ends in qualifies: a quiet
    /// run followed by more speech is a dip inside a sentence, and cutting
    /// there would keep audio whose words were already delivered, which the
    /// next buffer would deliver again.
    fn trailing_pause(&self) -> Option<Pause> {
        let quiet = (0..self.squares.len())
            .rev()
            .take_while(|&frame| !self.is_loud(frame))
            .count();
        if quiet < TRIM_SILENCE_FRAMES {
            return None;
        }
        let start = self.squares.len() - quiet;
        Some(self.pause_in(start..self.squares.len()))
    }

    /// The pause after a word timed over frames `word`. It opens right
    /// after speech, inside the timing or within `HEARD_MARGIN_FRAMES` past
    /// it, and stays free of speech long enough to trust before `until`.
    ///
    /// The word must sound before the pause, though its timing may be off
    /// at either end. An early start leaves only a neighbour's last frames
    /// before the pause, with the word after it. A late end runs past the
    /// pause into the next words. So the pause counts when the rest of the
    /// timing is quiet, or when more speech precedes it than a neighbour
    /// leaves.
    ///
    /// Quiet beside the loudest frame is not enough here. A soft word after
    /// a loud one reads as quiet, and a cut there splits it.
    fn pause_after(&self, word: std::ops::Range<usize>, until: usize) -> Option<Pause> {
        let until = until.min(self.squares.len());
        let quiet_from = |start: usize| {
            (start..until)
                .take_while(|&frame| !self.is_speech(frame))
                .count()
        };
        let opens = word.start + 1..word.end + HEARD_MARGIN_FRAMES;
        let start = opens.take_while(|&frame| frame < until).find(|&frame| {
            let quiet = quiet_from(frame);
            let sound = (word.start..frame)
                .rev()
                .take_while(|&frame| self.is_speech(frame))
                .count();
            let rest_is_quiet = frame + quiet >= word.end.min(until);
            quiet >= TRIM_SILENCE_FRAMES
                && sound > 0
                && (rest_is_quiet || sound > HEARD_MARGIN_FRAMES)
        })?;
        Some(self.pause_in(start..start + quiet_from(start)))
    }

    fn pause_in(&self, quiet: std::ops::Range<usize>) -> Pause {
        let at = quiet.start + quiet.len() / 2;
        Pause {
            at: at * TRIM_FRAME_SAMPLES,
            level: self.squares[at..quiet.end]
                .iter()
                .copied()
                .fold(0.0_f32, f32::max),
        }
    }

    /// Where speech no heard word accounts for begins, at or after `from`:
    /// the first of enough speech frames in a row outside every word's
    /// timing. Untimed words vouch for the whole buffer.
    ///
    /// Before the last heard word, only loud frames count. The model skipped
    /// past softer sound there to reach that word, so it is background. Past
    /// the last heard word, soft sound may be words the model has not caught
    /// yet.
    fn unheard_speech(&self, buffer_start: u64, words: &[Word], from: u64) -> Option<u64> {
        let frame =
            |position: u64| position.saturating_sub(buffer_start) as usize / TRIM_FRAME_SAMPLES;
        let mut heard = vec![false; self.squares.len()];
        for word in words {
            let span = word.span.as_ref()?;
            let first = frame(span.start).saturating_sub(HEARD_MARGIN_FRAMES);
            let last = (frame(span.end) + HEARD_MARGIN_FRAMES).min(heard.len());
            heard[first.min(last)..last].fill(true);
        }
        let past_last_word = heard
            .iter()
            .rposition(|&heard| heard)
            .map_or(0, |last| last + 1);
        let mut run = 0;
        for (index, &heard) in heard.iter().enumerate().skip(frame(from)) {
            let speech = if index < past_last_word {
                self.is_loud(index)
            } else {
                self.is_speech(index)
            };
            run = if speech && !heard { run + 1 } else { 0 };
            if run > UNHEARD_SPEECH_FRAMES {
                let first = index + 1 - run;
                return Some(buffer_start + (first * TRIM_FRAME_SAMPLES) as u64);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests;
