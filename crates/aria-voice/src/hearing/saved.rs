//! Decodes recordings after capture ends. Long pauses can make a recognizer
//! invent words.

use std::ops::Range;
use std::sync::Arc;

use aria_kit::audio::RecordingReader;
use aria_kit::transcription::{
    Heard, HeardUpdate, Horizon, Pulled, next_heard, next_heard_update_within,
};
use aria_kit::voice_activity::{SpeechMap, VoiceActivityDetector};

use super::{SKIPPED_GAP, lead_in, phrases, start_with_lead_in};
use crate::stt::{Operation, Recognizer, Transcript, TranscriptionError};

pub(crate) struct Utterances {
    speech: Arc<SpeechMap>,
    lead_in: u64,
}

impl Utterances {
    pub(super) fn heard_by<V: VoiceActivityDetector>(speech: Arc<SpeechMap>) -> Self {
        Self {
            speech,
            lead_in: lead_in::<V>(),
        }
    }

    // Trimming even a short initial pause shifts every later window.
    // A recognizer can lose a sentence when a window starts mid-word.
    fn spans(&self, held: Range<u64>) -> Vec<Range<u64>> {
        if self.speech.is_broken() {
            return vec![held];
        }
        let mut spans = Vec::new();
        let mut quiet_from = held.start;
        for phrase in phrases(&self.speech, held.start) {
            let start = if phrase.start.saturating_sub(held.start) < SKIPPED_GAP {
                held.start
            } else {
                start_with_lead_in(phrase.start, self.lead_in, quiet_from)
            };
            let end = phrase.end.unwrap_or(held.end).min(held.end);
            if held.end - end < SKIPPED_GAP {
                spans.push(start..held.end);
                break;
            }
            spans.push(start..end);
            quiet_from = end;
        }
        spans
    }
}

/// Without a usable speech map, the decoder reads the whole recording.
/// Only agreement streams can skip gaps after decoding starts.
/// Other local engines can skip only leading silence.
pub(crate) fn decode_saved<T: Recognizer>(
    operation: &mut Operation<'_, T>,
    recording: &mut RecordingReader,
    utterances: Option<Utterances>,
    mut finalized: impl FnMut(Heard) -> Result<(), TranscriptionError>,
) -> Result<Transcript, TranscriptionError> {
    recording.fill().map_err(TranscriptionError::Capture)?;
    if let Some(utterances) = utterances {
        let held = recording.held_from()..recording.held_to();
        let spans = utterances.spans(held.clone());
        operation.set_speech_map(utterances.speech);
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
    use aria_kit::voice_activity::SpeechDetector;

    use super::*;
    use crate::dictation::testing::Loud;

    const LEAD_IN: u64 = 16;
    const WORD: u64 = 16_000;
    // The detector includes the closing silence in the utterance.
    const CLOSING: u64 = 11_200;

    fn detected(quiets: &[u64], trailing: u64) -> (Utterances, Range<u64>) {
        let mut audio = Vec::new();
        for &quiet in quiets {
            audio.resize(audio.len() + quiet as usize, 0.0);
            audio.resize(audio.len() + WORD as usize, 0.5);
        }
        audio.resize(audio.len() + trailing as usize, 0.0);
        let mut detector = SpeechDetector::new(Loud, 0);
        detector.hear(&audio).unwrap();
        let utterances = Utterances::heard_by::<Loud>(Arc::new(detector.map().clone()));
        (utterances, 0..audio.len() as u64)
    }

    #[test]
    fn long_quiet_is_skipped_before_between_and_after_speech() {
        let (utterances, held) =
            detected(&[SKIPPED_GAP, CLOSING + SKIPPED_GAP], CLOSING + SKIPPED_GAP);

        let first = SKIPPED_GAP;
        let second = first + WORD + CLOSING + SKIPPED_GAP;
        assert_eq!(
            utterances.spans(held),
            [
                first - LEAD_IN..first + WORD + CLOSING,
                second - LEAD_IN..second + WORD + CLOSING,
            ]
        );
    }

    #[test]
    fn lead_in_never_reaches_before_the_gap() {
        let (mut utterances, held) = detected(&[SKIPPED_GAP], 0);
        utterances.lead_in = 4 * WORD;

        assert_eq!(utterances.spans(held.clone()), std::slice::from_ref(&held));
    }

    #[test]
    fn shorter_quiet_leaves_the_recording_whole() {
        let short = SKIPPED_GAP - 4;

        let (utterances, held) = detected(&[short, CLOSING + short], CLOSING + short);

        assert_eq!(utterances.spans(held.clone()), std::slice::from_ref(&held));
    }

    #[test]
    fn a_recording_that_could_not_be_judged_is_read_whole() {
        let (mut utterances, held) = detected(&[2 * SKIPPED_GAP], 0);
        Arc::make_mut(&mut utterances.speech).break_off();

        assert_eq!(utterances.spans(held.clone()), std::slice::from_ref(&held));
    }
}
