//! The model an inference host serves, and one request run against it.

use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_stt::EngineConfig;
use tokio::sync::mpsc;

use aria_kit::audio::{Recording, RecordingReader, RecordingWriter};
use aria_kit::transcription::check_cancelled;
use aria_primitives::cancel::CancelToken;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::stt::{
    Recognizer, Stream, TranscriptSegment, TranscriptUpdate, Transcription, TranscriptionError,
};

use super::{OUTPUT_POLL, OUTPUT_STALL_TIMEOUT};
use crate::inference::{Completion, Event, Info, MAX_TEXT_BYTES, Start, Strategy};

pub(in crate::daemon) struct Engine {
    name: &'static str,
    stream: Option<Stream>,
    recognizer: Arc<Box<dyn Recognizer>>,
}

/// A request this engine accepted, and the reader its upload fills.
pub(in crate::daemon) struct Prepared {
    start: Start,
    recording: RecordingReader,
}

impl Engine {
    pub(super) fn load(
        config: EngineConfig,
        cancel: &CancelToken,
    ) -> Result<Self, TranscriptionError> {
        let (name, stream) = (config.name(), config.stream());
        let recognizer = config.load(cancel)?;
        Ok(Self::new(name, stream, recognizer))
    }

    pub(super) fn new(
        name: &'static str,
        stream: Option<Stream>,
        recognizer: Box<dyn Recognizer>,
    ) -> Self {
        Self {
            name,
            stream,
            recognizer: Arc::new(recognizer),
        }
    }

    pub(super) fn name(&self) -> &'static str {
        self.name
    }

    pub(in crate::daemon) fn info(&self) -> Info {
        Info {
            engine: self.name.to_owned(),
            full_context: self.stream.is_some_and(Stream::supports_full_context),
            strategy: if self.stream.is_some() {
                Strategy::Streaming
            } else {
                Strategy::Whole
            },
        }
    }

    /// Refuses a request this engine cannot serve before any audio arrives.
    pub(in crate::daemon) fn prepare(
        &self,
        start: Start,
    ) -> Result<(Prepared, RecordingWriter), RpcFailure> {
        if start.engine != self.name {
            return Err(RpcFailure::new(
                RpcErrorCode::Unsupported,
                "the requested engine is not loaded on this server",
            ));
        }
        if start.strategy == Strategy::Streaming && self.stream.is_none() {
            return Err(RpcFailure::new(
                RpcErrorCode::Unsupported,
                "the server engine does not support streaming",
            ));
        }
        let (recording, writer) = Recording::open();
        Ok((Prepared { start, recording }, writer))
    }

    pub(in crate::daemon) fn recognize(
        &self,
        prepared: Prepared,
        events: &mpsc::Sender<Event>,
        cancel: &CancelToken,
    ) -> Result<Completion, RpcFailure> {
        let Prepared {
            start,
            mut recording,
        } = prepared;
        let whole;
        let streaming;
        let mut operation = match (start.strategy, self.stream) {
            (Strategy::Streaming, Some(stream)) => {
                streaming = Transcription::stream(stream, Arc::clone(&self.recognizer));
                streaming.start_with(&start.language, cancel)
            }
            (Strategy::Whole, Some(stream)) => {
                streaming = Transcription::stream(stream, Arc::clone(&self.recognizer));
                streaming.start_whole(&start.language, cancel)
            }
            // `prepare` refuses streaming from an engine without a stream.
            (Strategy::Whole, None) | (Strategy::Streaming, None) => {
                whole = Transcription::complete(Arc::clone(&self.recognizer));
                whole.start_with(&start.language, cancel)
            }
        }
        .map_err(recognition_failure)?;
        let mut budget = OutputBudget::default();
        while let Some(update) = operation
            .next_update(&mut recording)
            .map_err(recognition_failure)?
        {
            check_cancelled(cancel).map_err(recognition_failure)?;
            // The client refuses a preview once a completion is claimed.
            if operation.completed().is_some()
                && matches!(update, TranscriptUpdate::Provisional { .. })
            {
                continue;
            }
            let completed = operation
                .completed()
                .map(|transcript| self.transcript(transcript.as_str()));
            budget.admit(&update, completed.as_ref())?;
            let decoded_to = operation.decoded_to();
            let update = match update {
                TranscriptUpdate::Finalized(segment) => {
                    let segment =
                        if segment.has_inferred_sources() && !start.accepts_inferred_sources {
                            segment.without_word_timings()
                        } else {
                            segment
                        };
                    TranscriptUpdate::Finalized(bounded_segment(segment, decoded_to)?)
                }
                provisional => provisional,
            };
            let retained_from = operation.retained_from().min(decoded_to);
            recording.release_before(retained_from);
            let event = Event::Update {
                update,
                retained_from,
                decoded_to,
                words_settled: operation.words_settled(),
                completed: completed.map(Box::new),
            };
            emit(event, events, OUTPUT_STALL_TIMEOUT, cancel)?;
        }
        check_cancelled(cancel).map_err(recognition_failure)?;
        let transcript = operation
            .completed()
            .ok_or_else(|| recognition_failure(TranscriptionError::NoSpeech))?;
        within_limit(transcript.as_str().len())?;
        Ok(self.transcript(transcript.as_str()))
    }

    fn transcript(&self, text: &str) -> Completion {
        Completion {
            text: text.to_owned(),
            engine: self.name.to_owned(),
        }
    }
}

/// What one operation may send: each text, and the finalized text in total.
#[derive(Default)]
struct OutputBudget {
    finalized: usize,
}

impl OutputBudget {
    fn admit(
        &mut self,
        update: &TranscriptUpdate,
        completed: Option<&Completion>,
    ) -> Result<(), RpcFailure> {
        let text = match update {
            TranscriptUpdate::Provisional { text, .. } => text.as_str(),
            TranscriptUpdate::Finalized(segment) => {
                let separator = usize::from(self.finalized > 0);
                self.finalized = self
                    .finalized
                    .saturating_add(separator)
                    .saturating_add(segment.as_str().len());
                segment.as_str()
            }
        };
        within_limit(text.len())?;
        within_limit(self.finalized)?;
        completed.map_or(Ok(()), |transcript| within_limit(transcript.text.len()))
    }
}

fn within_limit(bytes: usize) -> Result<(), RpcFailure> {
    if bytes > MAX_TEXT_BYTES {
        Err(RpcFailure::new(
            RpcErrorCode::PayloadTooLarge,
            "inference output exceeds its limit",
        ))
    } else {
        Ok(())
    }
}

/// Waits for room in a full queue until `timeout`, then fails Busy.
fn emit(
    mut event: Event,
    events: &mpsc::Sender<Event>,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<(), RpcFailure> {
    let deadline = Instant::now() + timeout;
    loop {
        check_cancelled(cancel).map_err(recognition_failure)?;
        match events.try_send(event) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(recognition_failure(TranscriptionError::Cancelled));
            }
            Err(mpsc::error::TrySendError::Full(pending)) => event = pending,
        }
        if Instant::now() >= deadline {
            return Err(RpcFailure::new(
                RpcErrorCode::Busy,
                "inference output is not being consumed",
            ));
        }
        std::thread::sleep(OUTPUT_POLL);
    }
}

/// Word timings can run past the audio actually received. A span is clipped
/// to it, and one that starts past it is a model fault.
fn bounded_segment(
    segment: TranscriptSegment,
    audio_end: u64,
) -> Result<TranscriptSegment, RpcFailure> {
    segment.bounded(audio_end).map_err(|_| {
        RpcFailure::new(
            RpcErrorCode::TranscriptionFailed,
            "inference returned an invalid audio span",
        )
    })
}

pub(super) fn recognition_failure(error: TranscriptionError) -> RpcFailure {
    let (code, message) = match error {
        TranscriptionError::Incomplete(_) => (
            RpcErrorCode::TranscriptionIncomplete,
            "the transcription contains unresolved speech",
        ),
        TranscriptionError::Cancelled => (RpcErrorCode::Cancelled, "inference was cancelled"),
        TranscriptionError::NoSpeech => (RpcErrorCode::NoSpeech, "no speech was transcribed"),
        TranscriptionError::UnsupportedLanguage { .. } => (
            RpcErrorCode::Unsupported,
            "the engine does not support the requested language",
        ),
        TranscriptionError::ModelUnavailable => (
            RpcErrorCode::SpeechModelUnavailable,
            "the speech model failed to load",
        ),
        TranscriptionError::Model { .. }
        | TranscriptionError::Load { .. }
        | TranscriptionError::Capture(_)
        | TranscriptionError::Inference { .. }
        | TranscriptionError::UnsupportedBackend { .. }
        | TranscriptionError::UnsupportedDevice { .. }
        | TranscriptionError::NoNativeStream
        | TranscriptionError::NoDelegatedOperation
        | TranscriptionError::LoadPanicked
        | TranscriptionError::InvalidSegment
        | TranscriptionError::Processing(_) => {
            (RpcErrorCode::TranscriptionFailed, "inference failed")
        }
    };
    RpcFailure::new(code, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event() -> Event {
        Event::Update {
            update: TranscriptUpdate::Provisional {
                text: "words".into(),
                source_window: None,
            },
            retained_from: 0,
            decoded_to: 0,
            words_settled: false,
            completed: None,
        }
    }

    #[test]
    fn output_backpressure_waits_for_room_and_respects_cancellation() {
        let (events, mut receiver) = mpsc::channel(1);
        events.try_send(event()).unwrap();
        let sending = events.clone();
        let worker = std::thread::spawn(move || {
            emit(
                event(),
                &sending,
                Duration::from_secs(1),
                &CancelToken::never(),
            )
        });
        std::thread::sleep(Duration::from_millis(20));
        assert!(!worker.is_finished());
        receiver.blocking_recv().unwrap();
        worker.join().unwrap().unwrap();
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert_eq!(
            emit(event(), &events, OUTPUT_STALL_TIMEOUT, &cancelled)
                .unwrap_err()
                .code,
            RpcErrorCode::Cancelled
        );
        assert_eq!(
            emit(
                event(),
                &events,
                Duration::from_millis(10),
                &CancelToken::never(),
            )
            .unwrap_err()
            .code,
            RpcErrorCode::Busy
        );
    }

    #[test]
    fn exported_word_timings_stop_at_real_audio_without_losing_the_span() {
        let tail = TranscriptSegment::new("tail words", Some(80..320)).unwrap();
        let bounded = bounded_segment(tail, 160).unwrap();
        assert_eq!(bounded.as_str(), "tail words");
        assert_eq!(bounded.span(), Some(80..160));
        let beyond_audio = TranscriptSegment::new("impossible", Some(160..320)).unwrap();
        assert_eq!(
            bounded_segment(beyond_audio, 160).unwrap_err().code,
            RpcErrorCode::TranscriptionFailed
        );
    }

    #[test]
    fn output_budget_bounds_each_text_and_the_finalized_total() {
        let half = "x".repeat(MAX_TEXT_BYTES / 2);
        let segment = || TranscriptUpdate::Finalized(TranscriptSegment::new(&half, None).unwrap());
        let mut budget = OutputBudget::default();
        assert!(budget.admit(&segment(), None).is_ok());
        assert_eq!(
            budget.admit(&segment(), None).unwrap_err().code,
            RpcErrorCode::PayloadTooLarge
        );
        let preview = TranscriptUpdate::Provisional {
            text: "x".repeat(MAX_TEXT_BYTES + 1),
            source_window: None,
        };
        assert!(OutputBudget::default().admit(&preview, None).is_err());
    }

    #[test]
    fn streaming_engine_reports_decoded_to_behind_buffered_audio() {
        use aria_kit::transcription::{Cadence, Hypothesis, Language, TimedWord, WindowOpening};

        struct Constant;

        impl Recognizer for Constant {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                Ok(Hypothesis::with_words(
                    "hello",
                    vec![TimedWord {
                        start: 0.0,
                        end: 0.05,
                    }],
                ))
            }
        }

        let engine = Engine::new(
            "test",
            Some(Stream::Agreement {
                cadence: Cadence::from_millis(100, 500),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            }),
            Box::new(Constant),
        );
        let (prepared, mut writer) = engine
            .prepare(Start {
                engine: "test".into(),
                language: Language::Automatic,
                strategy: Strategy::Streaming,
                accepts_inferred_sources: false,
            })
            .unwrap();
        writer.push(&[0.5; 24_000]);
        writer.finish();
        let (events, mut receiver) = mpsc::channel(32);

        engine
            .recognize(prepared, &events, &CancelToken::never())
            .unwrap();

        let Event::Update { decoded_to, .. } = receiver.try_recv().unwrap() else {
            panic!("first emitted event is an update");
        };
        assert_eq!(decoded_to, 8_000);
    }

    #[test]
    fn a_streaming_request_goes_on_past_a_disputed_word() {
        use aria_kit::transcription::{Cadence, Hypothesis, Language, TimedWord, WindowOpening};
        use std::sync::Mutex;

        struct Disputing(Arc<Mutex<Option<RecordingWriter>>>);

        impl Recognizer for Disputing {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                samples: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                let mut writer = self.0.lock().unwrap();
                if samples.len() >= 40_000 {
                    if let Some(writer) = writer.take() {
                        writer.finish();
                    }
                } else if let Some(writer) = writer.as_mut() {
                    writer.push(&[0.5; 8_000]);
                }
                let through = samples.len() as f32 / 16_000.;
                let (text, ends) = match samples.len() {
                    0..24_000 => ("code for", vec![0.2, 0.4]),
                    24_000..32_000 => ("code 49% is", vec![0.2, 0.5, through]),
                    _ => ("code 49% is ready", vec![0.2, 0.5, 1.4, through]),
                };
                let mut start = 0.;
                let words = ends
                    .into_iter()
                    .map(|end| TimedWord {
                        start: std::mem::replace(&mut start, end),
                        end,
                    })
                    .collect();
                Ok(Hypothesis::with_words(text, words))
            }
        }

        let live = Arc::new(Mutex::new(None));
        let engine = Engine::new(
            "test",
            Some(Stream::Agreement {
                cadence: Cadence::from_millis(500, 20_000),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            }),
            Box::new(Disputing(Arc::clone(&live))),
        );
        let (prepared, mut writer) = engine
            .prepare(Start {
                engine: "test".into(),
                language: Language::Automatic,
                strategy: Strategy::Streaming,
                accepts_inferred_sources: false,
            })
            .unwrap();
        writer.push(&[0.5; 8_000]);
        *live.lock().unwrap() = Some(writer);
        let (events, _receiver) = mpsc::channel(32);

        let completion = engine
            .recognize(prepared, &events, &CancelToken::never())
            .unwrap();

        assert_eq!(completion.text, "code for is ready");
    }

    #[test]
    fn whole_request_on_lead_in_stream_engine_preserves_closing_pad() {
        use aria_kit::transcription::{Cadence, Hypothesis, Language, WindowOpening};
        use std::sync::Mutex;

        struct RecordingLengths(Arc<Mutex<Vec<usize>>>);

        impl Recognizer for RecordingLengths {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                samples: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                self.0.lock().unwrap().push(samples.len());
                Ok(Hypothesis::new("hello"))
            }
        }

        let lengths = Arc::new(Mutex::new(Vec::new()));
        let engine = Engine::new(
            "parakeet",
            Some(Stream::Agreement {
                cadence: Cadence::from_millis(100, 500),
                opening: WindowOpening::OnLeadIn {
                    first_word_tolerance: Duration::ZERO,
                },
                decodes_any_length: true,
            }),
            Box::new(RecordingLengths(Arc::clone(&lengths))),
        );
        let (prepared, mut writer) = engine
            .prepare(Start {
                engine: "parakeet".into(),
                language: Language::Automatic,
                strategy: Strategy::Whole,
                accepts_inferred_sources: false,
            })
            .unwrap();
        writer.push(&[0.5; 16_000]);
        writer.finish();
        let (events, _receiver) = mpsc::channel(32);

        let completion = engine
            .recognize(prepared, &events, &CancelToken::never())
            .unwrap();
        assert_eq!(completion.text, "hello");
        assert_eq!(*lengths.lock().unwrap(), vec![32_000]);
    }
}
