//! Decodes recordings after capture ends. Long pauses can make a recognizer
//! invent words.

use std::ops::Range;
use std::sync::Arc;

use aria_kit::audio::RecordingReader;
use aria_kit::transcription::{
    DroppedWords, Heard, HeardUpdate, Horizon, Pulled, next_heard, next_heard_update_within,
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
    pub(crate) fn spans(&self, held: Range<u64>) -> Vec<Range<u64>> {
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

    pub(crate) fn operations<'a, T: Recognizer>(
        first: Operation<'a, T>,
        mut start: impl FnMut() -> Result<Operation<'a, T>, TranscriptionError>,
    ) -> impl FnMut() -> Result<Operation<'a, T>, TranscriptionError> {
        let served_by = first.served_by();
        let mut first = Some(first);
        move || {
            if let Some(operation) = first.take() {
                return Ok(operation);
            }
            let operation = start()?;
            // A server can change engines between requests. Never upload the
            // rest of this recording to a different engine.
            if operation.served_by() != served_by {
                return Err(TranscriptionError::incomplete(None));
            }
            Ok(operation)
        }
    }
}

pub(crate) fn decode_saved<'a, T: Recognizer, R: FromIterator<Transcript>>(
    operation: Operation<'a, T>,
    recording: &mut RecordingReader,
    utterances: Option<&Utterances>,
    start: impl FnMut() -> Result<Operation<'a, T>, TranscriptionError>,
    mut segments: Option<&mut Vec<Heard>>,
) -> Result<R, TranscriptionError> {
    recording.fill().map_err(TranscriptionError::Capture)?;
    let held = recording.held_from()..recording.held_to();
    let spans = utterances.map(|utterances| utterances.spans(held.clone()));
    // A horizon is a hard boundary only for agreement. Every other decoder
    // must see a recording that actually ends there, including on the server.
    let bounded = operation.honors_horizon();
    let contexts = spans
        .as_deref()
        .filter(|_| !bounded)
        .unwrap_or_else(|| std::slice::from_ref(&held));
    let mut next = Utterances::operations(operation, start);
    let transcripts: Vec<Transcript> = contexts
        .iter()
        .map(|source| {
            let mut operation = next()?;
            let mut phrase;
            let reader = if source == &held && (held.start == 0 || operation.served_by().is_none())
            {
                &mut *recording
            } else {
                phrase = RecordingReader::from_samples(recording.span(source.clone()));
                &mut phrase
            };
            let offset = source.start - reader.held_from();
            let mut first = true;
            let mut finalized = |heard: Heard| {
                let Some(segments) = segments.as_deref_mut() else {
                    return Ok(());
                };
                let mut heard = in_recording(heard, source, offset)?;
                if first && !segments.is_empty() {
                    heard.segment = heard.segment.with_dropped_words(DroppedWords::Before);
                }
                first = false;
                segments.push(heard);
                Ok(())
            };
            if bounded {
                if let Some(utterances) = utterances {
                    operation.set_speech_map(Arc::clone(&utterances.speech));
                }
                let spans = spans.as_deref().unwrap_or(contexts);
                decode_through_gaps(&mut operation, reader, spans, &mut finalized)?;
            }
            while let Some(heard) = next_heard(&mut operation, reader)? {
                finalized(heard)?;
            }
            let transcript = operation.finish(reader)?;
            if first && segments.is_some() {
                return Err(TranscriptionError::InvalidSegment);
            }
            Ok(transcript)
        })
        // A cough decoded on its own must not lose the phrases around it.
        .filter(|decoded| !matches!(decoded, Err(TranscriptionError::NoSpeech)))
        .collect::<Result<_, _>>()?;
    if transcripts.is_empty() {
        return Err(TranscriptionError::NoSpeech);
    }
    Ok(transcripts.into_iter().collect())
}

fn in_recording(
    mut heard: Heard,
    source: &Range<u64>,
    offset: u64,
) -> Result<Heard, TranscriptionError> {
    heard.segment = heard.segment.at_offset(offset)?;
    if [heard.segment.span(), heard.segment.source_window()]
        .into_iter()
        .flatten()
        .any(|span| span.start < source.start || span.start > span.end || span.end > source.end)
    {
        return Err(TranscriptionError::InvalidSegment);
    }
    if !heard.segment.has_word_timings() && heard.segment.source_window().is_none() {
        heard.segment = heard.segment.with_source_window(source.clone())?;
    }
    if heard.span.is_some() {
        heard.span = heard.segment.span();
    }
    heard.window = heard
        .span
        .clone()
        .or_else(|| heard.segment.source_window())
        .unwrap_or_else(|| source.clone());
    Ok(heard)
}

fn decode_through_gaps<T: Recognizer>(
    operation: &mut Operation<'_, T>,
    recording: &mut RecordingReader,
    spans: &[Range<u64>],
    mut finalized: impl FnMut(Heard) -> Result<(), TranscriptionError>,
) -> Result<(), TranscriptionError> {
    let end = recording.held_to();
    for span in spans {
        if span.start > operation.decoded_to() && !operation.skip_before(recording, span.start)? {
            return Err(TranscriptionError::incomplete(None));
        }
        if span.end == end {
            return Ok(());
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
    if !operation.skip_before(recording, end)? {
        return Err(TranscriptionError::incomplete(None));
    }
    Ok(())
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
