//! Decodes a recording heard to its end first: a saved one, or a press that
//! types only the owner's words once it ends. The decoder skips long quiet,
//! since a recognizer handed audio that holds no speech names words in it.

use std::ops::Range;
use std::sync::Arc;

use aria_kit::audio::RecordingReader;
use aria_kit::transcription::{
    Heard, HeardUpdate, Horizon, Pulled, next_heard, next_heard_update_within,
};
use aria_kit::voice_activity::{SpeechMap, VoiceActivityDetector};

use super::decoder::SKIPPED_GAP;
use super::lead_in;
use crate::stt::{Operation, Recognizer, Transcript, TranscriptionError};

/// Where a recording heard to its end holds speech.
pub(crate) struct Utterances {
    speech: Arc<SpeechMap>,
    /// How many samples before its speech an utterance is read from.
    lead_in: u64,
}

impl Utterances {
    pub(super) fn heard_by<V: VoiceActivityDetector>(speech: Arc<SpeechMap>) -> Self {
        Self {
            speech,
            lead_in: lead_in::<V>(),
        }
    }

    /// The spans of `held` a decoder reads: all of it but the quiet of at
    /// least [`SKIPPED_GAP`].
    ///
    /// Shorter quiet stays, even at the start. Skipping it would move every
    /// window decoded after it, and a recognizer can drop a sentence for
    /// where its window opens.
    fn spans(&self, held: Range<u64>) -> Vec<Range<u64>> {
        if self.speech.is_broken() {
            return vec![held];
        }
        let mut spans: Vec<Range<u64>> = Vec::new();
        let mut quiet_from = held.start;
        for utterance in self.speech.utterances_after(held.start) {
            let start = utterance.start();
            let end = utterance.end().unwrap_or(held.end).min(held.end);
            if start.saturating_sub(quiet_from) >= SKIPPED_GAP {
                spans.push(start.saturating_sub(self.lead_in).max(quiet_from)..end);
            } else if let Some(span) = spans.last_mut() {
                span.end = end;
            } else {
                spans.push(held.start..end);
            }
            quiet_from = end;
            if end == held.end {
                break;
            }
        }
        if let Some(last) = spans.last_mut()
            && held.end - last.end < SKIPPED_GAP
        {
            last.end = held.end;
        }
        spans
    }
}

/// Hands each finalized segment to `finalized`. Without `utterances`, it
/// reads the whole recording.
///
/// Only a stream decoded by agreement skips quiet between utterances and
/// after the last. Any other local engine skips it before the first.
pub(crate) fn decode_saved<T: Recognizer>(
    operation: &mut Operation<'_, T>,
    recording: &mut RecordingReader,
    utterances: Option<&Utterances>,
    mut finalized: impl FnMut(Heard) -> Result<(), TranscriptionError>,
) -> Result<Transcript, TranscriptionError> {
    recording.fill().map_err(TranscriptionError::Capture)?;
    if let Some(utterances) = utterances {
        let held = recording.held_from()..recording.held_to();
        let spans = utterances.spans(held.clone());
        operation.set_speech_map(Arc::clone(&utterances.speech));
        for span in &spans {
            if span.start > held.start {
                operation.skip_before(recording, span.start)?;
            }
            if span.end == held.end {
                break;
            }
            let horizon = Horizon::EndsAt(span.end);
            while let Some(Pulled::Update(update)) =
                next_heard_update_within(operation, recording, false, horizon)?
            {
                if let HeardUpdate::Finalized(heard) = update {
                    finalized(heard)?;
                }
            }
        }
        if spans.last().is_none_or(|last| last.end < held.end) {
            operation.skip_before(recording, held.end)?;
        }
    }
    while let Some(heard) = next_heard(operation, recording)? {
        finalized(heard)?;
    }
    operation.finish(recording)
}

#[cfg(test)]
mod tests {
    use aria_kit::speaker::{TurnFeed, VoiceprintTracker};
    use aria_kit::voice_activity::SpeechDetector;

    use super::*;
    use crate::dictation::testing::Loud;
    use crate::speaker::testing::Voice;

    const LEAD_IN: u64 = 16;
    const WORD: u64 = 16_000;
    /// Where the silence that closes an utterance ends, past its speech.
    const CLOSING: u64 = 11_200;

    /// The spans read of a recording made of `(quiet, word)` runs, then
    /// `rest` samples of quiet.
    fn spans(quiets: &[u64], rest: u64, broken: bool) -> (Vec<Range<u64>>, u64) {
        let mut audio = Vec::new();
        for &quiet in quiets {
            audio.resize(audio.len() + quiet as usize, 0.0);
            audio.resize(audio.len() + WORD as usize, 0.5);
        }
        audio.resize(audio.len() + rest as usize, 0.0);
        let mut recording = RecordingReader::from_samples(&audio);
        let speech = SpeechDetector::new(Loud, 0);
        let mut feed =
            TurnFeed::start(&mut recording, speech, None::<VoiceprintTracker<'_, Voice>>);
        feed.hear_rest();
        let mut speech = feed.speech().clone();
        if broken {
            speech.break_off();
        }
        let utterances = Utterances::heard_by::<Loud>(Arc::new(speech));
        let end = audio.len() as u64;
        (utterances.spans(0..end), end)
    }

    #[test]
    fn long_quiet_is_skipped_before_between_and_after_speech() {
        let (spans, _) = spans(
            &[SKIPPED_GAP, CLOSING + SKIPPED_GAP],
            CLOSING + SKIPPED_GAP,
            false,
        );

        let first = SKIPPED_GAP;
        let second = first + WORD + CLOSING + SKIPPED_GAP;
        assert_eq!(
            spans,
            [
                first - LEAD_IN..first + WORD + CLOSING,
                second - LEAD_IN..second + WORD + CLOSING,
            ]
        );
    }

    #[test]
    fn lead_in_never_reaches_before_the_gap() {
        let mut audio = vec![0.0; SKIPPED_GAP as usize];
        audio.extend(vec![0.5; WORD as usize]);
        let mut detector = SpeechDetector::new(Loud, 0);
        detector.hear(&audio).unwrap();
        let utterances = Utterances {
            speech: Arc::new(detector.map().clone()),
            lead_in: 4 * WORD,
        };
        let held = 0..audio.len() as u64;
        assert_eq!(utterances.spans(held.clone()), std::slice::from_ref(&held));
    }

    #[test]
    fn shorter_quiet_leaves_the_recording_whole() {
        let short = SKIPPED_GAP - 4;

        let (spans, end) = spans(&[short, CLOSING + short], CLOSING + short, false);

        assert_eq!(spans, std::slice::from_ref(&(0..end)));
    }

    #[test]
    fn a_recording_that_could_not_be_judged_is_read_whole() {
        let (spans, end) = spans(&[2 * SKIPPED_GAP], 0, true);

        assert_eq!(spans, std::slice::from_ref(&(0..end)));
    }
}
