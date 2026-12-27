use std::ops::Range;

use crate::inference::{
    Completion, Event, Info, MAX_AUDIO_SAMPLES, MAX_ENGINE_NAME_BYTES, MAX_TEXT_BYTES, Start,
    Strategy,
};
use crate::ipc::wire;
use aria_kit::transcription::{ClosingMark, HeardBoundary, MarkedWord};
use aria_voice::stt::{TranscriptSegment, TranscriptUpdate};

use super::ProtocolError;

impl From<Strategy> for i32 {
    fn from(strategy: Strategy) -> Self {
        match strategy {
            Strategy::Whole => wire::RecognitionStrategy::Whole.into(),
            Strategy::Streaming => wire::RecognitionStrategy::Streaming.into(),
        }
    }
}

impl TryFrom<i32> for Strategy {
    type Error = ProtocolError;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match wire::RecognitionStrategy::try_from(value) {
            Ok(wire::RecognitionStrategy::Whole) => Ok(Self::Whole),
            Ok(wire::RecognitionStrategy::Streaming) => Ok(Self::Streaming),
            _ => Err(ProtocolError::InvalidEnum {
                field: "recognition strategy",
                value,
            }),
        }
    }
}

impl TryFrom<wire::InferenceStart> for Start {
    type Error = ProtocolError;

    fn try_from(value: wire::InferenceStart) -> Result<Self, Self::Error> {
        if !valid_engine(&value.engine_id) {
            return Err(ProtocolError::InvalidInference);
        }
        Ok(Self {
            engine: value.engine_id,
            language: value
                .language
                .parse()
                .map_err(|_| ProtocolError::InvalidInference)?,
            strategy: value.strategy.try_into()?,
            accepts_inferred_sources: value.accepts_inferred_sources,
        })
    }
}

impl From<Start> for wire::InferenceStart {
    fn from(value: Start) -> Self {
        Self {
            engine_id: value.engine,
            language: value.language.as_str().to_owned(),
            strategy: value.strategy.into(),
            accepts_inferred_sources: value.accepts_inferred_sources,
        }
    }
}

impl From<Info> for wire::InferenceInfoResponse {
    fn from(value: Info) -> Self {
        let strategies = match value.strategy {
            Strategy::Whole => vec![Strategy::Whole.into()],
            Strategy::Streaming => vec![Strategy::Whole.into(), Strategy::Streaming.into()],
        };
        Self {
            engine_id: value.engine,
            strategies,
            full_context: value.full_context,
        }
    }
}

impl TryFrom<wire::InferenceInfoResponse> for Info {
    type Error = ProtocolError;

    fn try_from(value: wire::InferenceInfoResponse) -> Result<Self, Self::Error> {
        if !valid_engine(&value.engine_id) || value.strategies.len() > 2 {
            return Err(ProtocolError::InvalidInference);
        }
        let strategies = value
            .strategies
            .into_iter()
            .map(Strategy::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        if !strategies.contains(&Strategy::Whole) {
            return Err(ProtocolError::InvalidInference);
        }
        Ok(Self {
            engine: value.engine_id,
            full_context: value.full_context,
            strategy: if strategies.contains(&Strategy::Streaming) {
                Strategy::Streaming
            } else {
                Strategy::Whole
            },
        })
    }
}

impl From<Completion> for wire::InferenceComplete {
    fn from(value: Completion) -> Self {
        Self {
            text: value.text,
            engine_id: value.engine,
        }
    }
}

impl TryFrom<wire::InferenceComplete> for Completion {
    type Error = ProtocolError;

    fn try_from(value: wire::InferenceComplete) -> Result<Self, Self::Error> {
        if !valid_text(&value.text) || !valid_engine(&value.engine_id) {
            return Err(ProtocolError::InvalidInference);
        }
        Ok(Self {
            text: value.text,
            engine: value.engine_id,
        })
    }
}

impl From<Event> for wire::InferenceResponse {
    fn from(value: Event) -> Self {
        use wire::inference_response::Body;
        let body = match value {
            Event::Complete(transcript) => Body::Complete(transcript.into()),
            Event::Update {
                update,
                retained_from,
                decoded_to,
                words_settled,
                completed,
            } => {
                let mut provisional_source_window = None;
                let body = match update {
                    TranscriptUpdate::Provisional {
                        text,
                        source_window,
                    } => {
                        provisional_source_window = source_window.map(wire_span);
                        wire::inference_update::Body::Provisional(text)
                    }
                    TranscriptUpdate::Finalized(segment) => {
                        let marked = segment.boundary_before().marked_word();
                        let comma_before = match segment.boundary_before() {
                            HeardBoundary::GoesOn => Some(false),
                            HeardBoundary::GoesOnAfterComma => Some(true),
                            HeardBoundary::Unknown
                            | HeardBoundary::Ended
                            | HeardBoundary::Marked(_) => None,
                        };
                        wire::inference_update::Body::Finalized(wire::InferenceSegment {
                            sentence_ended_before: segment.sentence_ended_before(),
                            closing_mark_before: marked
                                .map(|marked| wire_closing_mark(marked.mark()).into()),
                            marked_word_before: marked.map(|marked| marked.word().to_owned()),
                            comma_before,
                            source_window: segment.source_window().map(wire_span),
                            words: segment
                                .word_sources()
                                .into_iter()
                                .flatten()
                                .cloned()
                                .map(wire_span)
                                .collect(),
                            inferred_word_indices: segment
                                .inferred_sources()
                                .map(|(index, _)| {
                                    u32::try_from(index).expect("text fits MAX_TEXT_BYTES")
                                })
                                .collect(),
                            shared_sources: segment
                                .shared_sources()
                                .iter()
                                .cloned()
                                .map(wire_span)
                                .collect(),
                            span: segment.span().map(wire_span),
                            text: segment.into_text(),
                        })
                    }
                };
                Body::Update(wire::InferenceUpdate {
                    retained_from_sample: retained_from,
                    decoded_to_sample: Some(decoded_to),
                    words_settled: Some(words_settled),
                    body: Some(body),
                    completed: completed.map(|claim| Box::new((*claim).into())),
                    provisional_source_window,
                })
            }
        };
        Self { body: Some(body) }
    }
}

impl TryFrom<wire::InferenceResponse> for Event {
    type Error = ProtocolError;

    fn try_from(value: wire::InferenceResponse) -> Result<Self, Self::Error> {
        match value.body.ok_or(ProtocolError::InvalidInference)? {
            wire::inference_response::Body::Complete(value) => {
                Ok(Self::Complete(value.try_into()?))
            }
            wire::inference_response::Body::Update(value) => {
                let decoded_to = value
                    .decoded_to_sample
                    .ok_or(ProtocolError::InvalidInference)?;
                if decoded_to > MAX_AUDIO_SAMPLES || value.retained_from_sample > decoded_to {
                    return Err(ProtocolError::InvalidInference);
                }
                let body = value.body.ok_or(ProtocolError::InvalidInference)?;
                let update = match (body, value.provisional_source_window) {
                    (wire::inference_update::Body::Provisional(text), window) => {
                        preview(text, window, decoded_to)?
                    }
                    (wire::inference_update::Body::Finalized(segment), None) => {
                        TranscriptUpdate::Finalized(finalized(segment, decoded_to)?)
                    }
                    (wire::inference_update::Body::Finalized(_), Some(_misplaced)) => {
                        return Err(ProtocolError::InvalidInference);
                    }
                };
                let words_settled = value.words_settled.unwrap_or_else(|| {
                    value.completed.is_none()
                        && !matches!(
                            &update,
                            TranscriptUpdate::Provisional { text, .. } if !text.trim().is_empty()
                        )
                });
                Ok(Self::Update {
                    update,
                    retained_from: value.retained_from_sample,
                    decoded_to,
                    words_settled,
                    completed: value
                        .completed
                        .map(|claim| Completion::try_from(*claim).map(Box::new))
                        .transpose()?,
                })
            }
        }
    }
}

fn preview(
    text: String,
    window: Option<wire::InferenceSpan>,
    decoded_to: u64,
) -> Result<TranscriptUpdate, ProtocolError> {
    if !valid_text(&text)
        || window
            .as_ref()
            .is_some_and(|span| out_of_bounds(span, decoded_to))
    {
        return Err(ProtocolError::InvalidInference);
    }
    Ok(TranscriptUpdate::Provisional {
        text,
        source_window: window.map(|span| span.start_sample..span.end_sample),
    })
}

fn finalized(
    segment: wire::InferenceSegment,
    decoded_to: u64,
) -> Result<TranscriptSegment, ProtocolError> {
    if !valid_text(&segment.text)
        || segment
            .shared_sources
            .iter()
            .any(|span| out_of_bounds(span, decoded_to))
        || segment
            .source_window
            .as_ref()
            .is_some_and(|span| out_of_bounds(span, decoded_to))
        || segment
            .span
            .as_ref()
            .is_some_and(|span| out_of_bounds(span, decoded_to))
    {
        return Err(ProtocolError::InvalidInference);
    }
    let span = segment.span.map(|span| span.start_sample..span.end_sample);
    let mut finalized =
        TranscriptSegment::new(segment.text, span).map_err(|_| ProtocolError::InvalidInference)?;
    if !segment.words.is_empty() || !segment.inferred_word_indices.is_empty() {
        let words = segment
            .words
            .into_iter()
            .map(|word| word.start_sample..word.end_sample)
            .collect();
        let inferred = segment
            .inferred_word_indices
            .into_iter()
            .map(|index| index as usize)
            .collect();
        finalized = finalized
            .with_word_sources(words, inferred)
            .map_err(|_| ProtocolError::InvalidInference)?;
    }
    if !segment.shared_sources.is_empty() {
        let sources = segment
            .shared_sources
            .into_iter()
            .map(|span| span.start_sample..span.end_sample)
            .collect();
        finalized = finalized
            .with_shared_sources(sources)
            .map_err(|_| ProtocolError::InvalidInference)?;
    }
    if let Some(window) = segment.source_window {
        finalized = finalized
            .with_source_window(window.start_sample..window.end_sample)
            .map_err(|_| ProtocolError::InvalidInference)?;
    }
    let boundary = match (
        segment.sentence_ended_before,
        segment.closing_mark_before,
        segment.marked_word_before,
        segment.comma_before,
    ) {
        (Some(false), None, None, Some(false)) => HeardBoundary::GoesOn,
        // A sender that predates `comma_before` may have heard a comma. Assuming
        // one only keeps a repeat. Missing one drops a meant word.
        (Some(false), None, None, Some(true) | None) => HeardBoundary::GoesOnAfterComma,
        (None, None, None, None) => HeardBoundary::Unknown,
        (Some(true), None, None, None) => HeardBoundary::Ended,
        (Some(true), Some(mark), word, None) => match marked_word(mark, word)? {
            Some(marked) => HeardBoundary::Marked(marked),
            None => HeardBoundary::Ended,
        },
        _ => return Err(ProtocolError::InvalidInference),
    };
    Ok(finalized.with_boundary_before(boundary))
}

fn wire_closing_mark(mark: ClosingMark) -> wire::ClosingMark {
    match mark {
        ClosingMark::Period => wire::ClosingMark::Period,
        ClosingMark::Question => wire::ClosingMark::Question,
        ClosingMark::Exclamation => wire::ClosingMark::Exclamation,
    }
}

/// `None` for a mark this build doesn't know, or one without its word: the
/// sentence still ends there, with no mark to type.
fn marked_word(mark: i32, word: Option<String>) -> Result<Option<MarkedWord>, ProtocolError> {
    let mark = match wire::ClosingMark::try_from(mark) {
        Ok(wire::ClosingMark::Unspecified) => return Err(ProtocolError::InvalidInference),
        Ok(wire::ClosingMark::Period) => Some(ClosingMark::Period),
        Ok(wire::ClosingMark::Question) => Some(ClosingMark::Question),
        Ok(wire::ClosingMark::Exclamation) => Some(ClosingMark::Exclamation),
        Err(_) => None,
    };
    match word {
        Some(word) if word.is_empty() || !valid_text(&word) => Err(ProtocolError::InvalidInference),
        word => Ok(mark
            .zip(word)
            .map(|(mark, word)| MarkedWord::new(word, mark))),
    }
}

fn valid_text(text: &str) -> bool {
    text.len() <= MAX_TEXT_BYTES
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

fn valid_engine(engine: &str) -> bool {
    !engine.is_empty() && engine.len() <= MAX_ENGINE_NAME_BYTES && valid_text(engine)
}

fn wire_span(span: Range<u64>) -> wire::InferenceSpan {
    wire::InferenceSpan {
        start_sample: span.start,
        end_sample: span.end,
    }
}

fn out_of_bounds(span: &wire::InferenceSpan, decoded_to: u64) -> bool {
    span.start_sample > span.end_sample || span.end_sample > decoded_to
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inference_rejects_control_and_line_break_characters() {
        for bad in [
            "run\nls",
            "run\rls",
            "tab\there",
            "esc\u{1b}[31m",
            "line\u{2028}sep",
            "para\u{2029}sep",
        ] {
            assert!(
                Completion::try_from(wire::InferenceComplete {
                    text: bad.into(),
                    engine_id: "whisper".into(),
                })
                .is_err(),
                "completion accepted {bad:?}"
            );
            assert!(
                Event::try_from(wire::InferenceResponse {
                    body: Some(wire::inference_response::Body::Update(
                        wire::InferenceUpdate {
                            retained_from_sample: 0,
                            decoded_to_sample: Some(16),
                            body: Some(wire::inference_update::Body::Provisional(bad.into())),
                            ..Default::default()
                        },
                    )),
                })
                .is_err(),
                "provisional accepted {bad:?}"
            );
            assert!(
                Event::try_from(wire::InferenceResponse {
                    body: Some(wire::inference_response::Body::Update(
                        wire::InferenceUpdate {
                            retained_from_sample: 0,
                            decoded_to_sample: Some(16),
                            body: Some(wire::inference_update::Body::Finalized(
                                wire::InferenceSegment {
                                    text: bad.into(),
                                    ..Default::default()
                                },
                            )),
                            ..Default::default()
                        },
                    )),
                })
                .is_err(),
                "finalized accepted {bad:?}"
            );
            assert!(
                Event::try_from(wire::InferenceResponse {
                    body: Some(wire::inference_response::Body::Update(
                        wire::InferenceUpdate {
                            retained_from_sample: 0,
                            decoded_to_sample: Some(16),
                            body: Some(wire::inference_update::Body::Finalized(
                                wire::InferenceSegment {
                                    text: "ok".into(),
                                    sentence_ended_before: Some(true),
                                    closing_mark_before: Some(wire::ClosingMark::Period.into()),
                                    marked_word_before: Some(bad.into()),
                                    ..Default::default()
                                },
                            )),
                            ..Default::default()
                        },
                    )),
                })
                .is_err(),
                "marked_word_before accepted {bad:?}"
            );
        }
    }

    #[test]
    fn inference_rejects_unknown_strategy_and_invalid_language() {
        for strategy in [0, 3, -1] {
            assert!(Strategy::try_from(strategy).is_err());
        }
        assert!(
            Start::try_from(wire::InferenceStart {
                engine_id: "whisper".into(),
                language: "not a language".into(),
                strategy: Strategy::Whole.into(),
                ..Default::default()
            })
            .is_err()
        );
    }

    #[test]
    fn inference_updates_preserve_timing_retention_and_completion() {
        let event = Event::Update {
            update: TranscriptUpdate::Finalized(
                TranscriptSegment::new("words", Some(12..24)).unwrap(),
            ),
            retained_from: 8,
            decoded_to: 32,
            words_settled: true,
            completed: Some(Box::new(Completion {
                text: "words".into(),
                engine: "whisper".into(),
            })),
        };
        let Event::Update {
            update,
            retained_from,
            decoded_to,
            words_settled,
            completed,
        } = Event::try_from(wire::InferenceResponse::from(event)).unwrap()
        else {
            panic!("an update stays an update");
        };
        let TranscriptUpdate::Finalized(segment) = update else {
            panic!("a finalized segment stays finalized");
        };
        assert_eq!(segment.as_str(), "words");
        assert_eq!(segment.span(), Some(12..24));
        assert_eq!(retained_from, 8);
        assert_eq!(decoded_to, 32);
        assert!(words_settled);
        assert_eq!(completed.unwrap().text, "words");
    }

    #[test]
    fn inference_previews_preserve_optional_source_windows() {
        for window in [None, Some(8..32)] {
            let event = Event::Update {
                update: TranscriptUpdate::Provisional {
                    text: "words".into(),
                    source_window: window.clone(),
                },
                retained_from: 8,
                decoded_to: 32,
                words_settled: false,
                completed: None,
            };
            let response = wire::InferenceResponse::from(event);
            let Event::Update {
                update:
                    TranscriptUpdate::Provisional {
                        text,
                        source_window,
                    },
                ..
            } = Event::try_from(response).unwrap()
            else {
                panic!("a preview stays provisional");
            };
            assert_eq!(text, "words");
            assert_eq!(source_window, window);
        }
    }

    fn update_mut(response: &mut wire::InferenceResponse) -> &mut wire::InferenceUpdate {
        let Some(wire::inference_response::Body::Update(update)) = &mut response.body else {
            panic!("the response carries an update");
        };
        update
    }

    fn finalized_mut(response: &mut wire::InferenceResponse) -> &mut wire::InferenceSegment {
        let Some(wire::inference_update::Body::Finalized(segment)) = &mut update_mut(response).body
        else {
            panic!("the update carries a finalized segment");
        };
        segment
    }

    #[test]
    fn inference_rejects_invalid_or_misplaced_preview_sources() {
        let response = wire::InferenceResponse::from(Event::Update {
            update: TranscriptUpdate::Provisional {
                text: "words".into(),
                source_window: Some(8..32),
            },
            retained_from: 8,
            decoded_to: 32,
            words_settled: false,
            completed: None,
        });
        let reversed = std::ops::Range { start: 32, end: 8 };
        for window in [reversed, 8..33] {
            let mut invalid = response.clone();
            update_mut(&mut invalid).provisional_source_window = Some(wire_span(window));
            assert!(Event::try_from(invalid).is_err());
        }
        let mut invalid = response;
        update_mut(&mut invalid).body = Some(wire::inference_update::Body::Finalized(
            wire::InferenceSegment {
                text: "words".into(),
                ..Default::default()
            },
        ));
        assert!(Event::try_from(invalid).is_err());
    }

    fn decoded_segment(response: wire::InferenceResponse) -> TranscriptSegment {
        let Event::Update {
            update: TranscriptUpdate::Finalized(segment),
            ..
        } = Event::try_from(response).unwrap()
        else {
            panic!("a finalized segment stays finalized");
        };
        segment
    }

    fn finalized_response(
        segment: TranscriptSegment,
        retained_from: u64,
        decoded_to: u64,
    ) -> wire::InferenceResponse {
        Event::Update {
            update: TranscriptUpdate::Finalized(segment),
            retained_from,
            decoded_to,
            words_settled: false,
            completed: None,
        }
        .into()
    }

    #[test]
    fn inferred_words_do_not_borrow_their_neighbors_speaker_evidence() {
        let segment = TranscriptSegment::new("R S now", Some(0..45))
            .unwrap()
            .with_source_window(0..96)
            .unwrap();
        let aligned = finalized_response(
            segment
                .clone()
                .with_word_sources(vec![0..18, 0..18, 25..45], vec![0, 1])
                .unwrap(),
            0,
            96,
        );
        for indices in [vec![3], vec![1, 1], vec![1, 0]] {
            let mut invalid = aligned.clone();
            finalized_mut(&mut invalid).inferred_word_indices = indices;
            assert!(Event::try_from(invalid).is_err());
        }
        let mut mixed = aligned;
        finalized_mut(&mut mixed)
            .shared_sources
            .push(wire_span(0..18));
        assert!(Event::try_from(mixed).is_err());
        let shared = finalized_response(
            segment.with_shared_sources(vec![0..10, 12..18]).unwrap(),
            0,
            96,
        );
        assert_eq!(
            decoded_segment(shared.clone()).shared_sources(),
            &[0..10, 12..18]
        );
        let mut invalid = shared.clone();
        finalized_mut(&mut invalid).inferred_word_indices.push(0);
        assert!(Event::try_from(invalid).is_err());
        let mut invalid = shared;
        finalized_mut(&mut invalid)
            .shared_sources
            .push(wire_span(44..46));
        assert!(Event::try_from(invalid).is_err());
    }

    #[test]
    fn inference_carries_the_boundary_before_a_segment() {
        let sent = |boundary| {
            let segment = TranscriptSegment::new("one", None)
                .unwrap()
                .with_boundary_before(boundary);
            finalized_response(segment, 0, 0)
        };
        let marked = HeardBoundary::Marked(MarkedWord::new("works", ClosingMark::Question));
        for boundary in [
            HeardBoundary::Unknown,
            HeardBoundary::GoesOn,
            HeardBoundary::GoesOnAfterComma,
            HeardBoundary::Ended,
            marked.clone(),
        ] {
            assert_eq!(
                decoded_segment(sent(boundary.clone())).boundary_before(),
                &boundary
            );
        }
        let mut goes_on = sent(HeardBoundary::GoesOn);
        assert_eq!(
            finalized_mut(&mut goes_on).sentence_ended_before,
            Some(false)
        );
        assert_eq!(finalized_mut(&mut goes_on).closing_mark_before, None);

        let mut older = goes_on;
        finalized_mut(&mut older).comma_before = None;
        assert_eq!(
            decoded_segment(older).boundary_before(),
            &HeardBoundary::GoesOnAfterComma
        );
        for boundary in [HeardBoundary::Unknown, HeardBoundary::Ended, marked.clone()] {
            let mut invalid = sent(boundary.clone());
            finalized_mut(&mut invalid).comma_before = Some(true);
            assert!(Event::try_from(invalid).is_err(), "{boundary:?}");
        }

        let question = sent(marked);
        assert_eq!(
            finalized_mut(&mut question.clone()).marked_word_before,
            Some("works".to_owned())
        );
        let ended = HeardBoundary::Ended;
        // A sender older than the mark's word still reads as a sentence
        // end, with no mark typed.
        let mut older = question.clone();
        finalized_mut(&mut older).marked_word_before = None;
        assert_eq!(decoded_segment(older).boundary_before(), &ended);
        // A mark from a newer sender does too.
        let mut newer = question.clone();
        finalized_mut(&mut newer).closing_mark_before = Some(99);
        assert_eq!(decoded_segment(newer).boundary_before(), &ended);
        for word in [String::new(), "x".repeat(MAX_TEXT_BYTES + 1)] {
            let mut invalid = question.clone();
            finalized_mut(&mut invalid).marked_word_before = Some(word);
            assert!(Event::try_from(invalid).is_err());
        }
        let mut markless = question.clone();
        finalized_mut(&mut markless).closing_mark_before = None;
        assert!(Event::try_from(markless).is_err());
        let period = wire::ClosingMark::Period.into();
        let unspecified = wire::ClosingMark::Unspecified.into();
        for (ended, mark) in [
            (Some(true), unspecified),
            (Some(false), period),
            (None, period),
        ] {
            let mut invalid = question.clone();
            finalized_mut(&mut invalid).sentence_ended_before = ended;
            finalized_mut(&mut invalid).closing_mark_before = Some(mark);
            assert!(Event::try_from(invalid).is_err(), "{ended:?} {mark}");
        }
    }

    #[test]
    fn inference_preserves_word_spans_and_rejects_invalid_alignment() {
        let response = finalized_response(
            TranscriptSegment::new("one two", Some(12..24))
                .unwrap()
                .with_word_spans(vec![12..16, 18..24])
                .unwrap()
                .with_source_window(8..32)
                .unwrap(),
            8,
            32,
        );
        let segment = decoded_segment(response.clone());
        assert_eq!(segment.word_spans(), Some(&[12..16, 18..24][..]));
        assert_eq!(segment.source_window(), Some(8..32));
        let mut one_word_short = response.clone();
        finalized_mut(&mut one_word_short).words = vec![wire_span(12..16)];
        assert!(Event::try_from(one_word_short).is_err());
        // 13..32 leaves out the start of the span; 9..33 reaches past decoded_to.
        for window in [13..32, 9..33] {
            let mut invalid = response.clone();
            finalized_mut(&mut invalid).source_window = Some(wire_span(window));
            assert!(Event::try_from(invalid).is_err());
        }
    }

    #[test]
    fn inference_updates_reject_missing_fields_and_impossible_positions() {
        assert!(Event::try_from(wire::InferenceResponse { body: None }).is_err());
        let update = |retained_from, decoded_to, span: (u64, u64)| wire::InferenceUpdate {
            retained_from_sample: retained_from,
            decoded_to_sample: decoded_to,
            words_settled: None,
            provisional_source_window: None,
            body: Some(wire::inference_update::Body::Finalized(
                wire::InferenceSegment {
                    text: "private words".into(),
                    span: Some(wire::InferenceSpan {
                        start_sample: span.0,
                        end_sample: span.1,
                    }),
                    ..Default::default()
                },
            )),
            completed: None,
        };
        let cases = [
            update(0, None, (0, 10)),
            update(11, Some(10), (0, 10)),
            update(0, Some(MAX_AUDIO_SAMPLES + 1), (0, 10)),
            update(0, Some(10), (0, 11)),
            update(0, Some(10), (8, 4)),
            update(0, Some(MAX_AUDIO_SAMPLES), (0, MAX_AUDIO_SAMPLES + 1)),
            wire::InferenceUpdate {
                body: None,
                ..update(0, Some(10), (0, 10))
            },
        ];
        for update in cases {
            let response = wire::InferenceResponse {
                body: Some(wire::inference_response::Body::Update(update)),
            };
            let error = Event::try_from(response).err().unwrap();
            assert_eq!(error.to_string(), "invalid inference message");
        }
    }

    #[test]
    fn older_host_updates_without_words_settled_keep_live_finalized_updates_settled() {
        let cases = [
            (
                TranscriptUpdate::Finalized(TranscriptSegment::new("hello", Some(0..16)).unwrap()),
                None,
                true,
            ),
            (
                TranscriptUpdate::Provisional {
                    text: "waiting".into(),
                    source_window: None,
                },
                None,
                false,
            ),
            (
                TranscriptUpdate::Finalized(TranscriptSegment::new("hello", Some(0..16)).unwrap()),
                Some(Box::new(Completion {
                    text: "hello world".into(),
                    engine: "test".into(),
                })),
                false,
            ),
        ];
        for (update, completed, expected) in cases {
            let mut response = wire::InferenceResponse::from(Event::Update {
                update,
                retained_from: 0,
                decoded_to: 16,
                words_settled: !expected,
                completed,
            });
            update_mut(&mut response).words_settled = None;
            let Event::Update { words_settled, .. } = Event::try_from(response).unwrap() else {
                panic!("update expected");
            };
            assert_eq!(words_settled, expected);
        }
    }
}
