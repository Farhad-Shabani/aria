use std::sync::{Arc, Mutex};

use aria_kit::cancel::CancelToken;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::{
    DeliveryError, DeliveryOutcome, Destination, OutputMode, TextDelivery,
};

use crate::dictation::testing::{CallLog, settings};
use crate::dictation::{
    CaptionSnapshot, Cleanup, DeliveryMode, DictationEvent, DictationEventEmitter,
    DictationSettings, DictationStage, GhostSnapshot, PressNames, VocabularyLookup,
    VocabularyOutcome, VocabularyReadiness,
};
use crate::stt::{ChunkStream, Emitted, Hypothesis, Language, Recognizer, TranscriptionError};

pub(super) struct Answering(pub(super) &'static str);

impl Recognizer for Answering {
    fn validate_language(
        &self,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        _samples: &[f32],
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        Ok(Hypothesis::new(self.0))
    }

    fn open_stream(
        &self,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        Ok(Some(Box::new(Self(self.0))))
    }
}

impl ChunkStream for Answering {
    fn chunk_samples(&self) -> usize {
        16_000
    }

    fn feed(&mut self, _chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
        Ok(Emitted {
            words: Hypothesis::new(std::mem::take(&mut self.0)),
            joins_previous: false,
        })
    }
}

pub(super) fn with_cleanup(
    mut settings: DictationSettings,
    cleanup: bool,
    backtrack: bool,
) -> DictationSettings {
    settings.cleanup = Cleanup {
        enabled: cleanup,
        fillers: true,
        backtrack,
        llm: true,
        target: None,
    };
    settings
}

pub(super) fn caption_events() -> (
    DictationEventEmitter,
    std::sync::mpsc::Receiver<CaptionSnapshot>,
) {
    let (send, receive) = std::sync::mpsc::channel();
    // Unbounded and on the emitting thread: the daemon's subscription
    // drops events once 16 wait, and a slow run fills that with levels.
    let events = DictationEventEmitter::forwarded_by(move |event| {
        if let DictationEvent::Caption(caption) = event {
            let _ = send.send(caption);
        }
    });
    (events, receive)
}

pub(super) fn stage_events() -> (
    DictationEventEmitter,
    std::sync::mpsc::Receiver<DictationStage>,
) {
    let (send, receive) = std::sync::mpsc::channel();
    let events = DictationEventEmitter::forwarded_by(move |event| {
        if let DictationEvent::Stage(stage) = event {
            let _ = send.send(stage);
        }
    });
    (events, receive)
}

pub(super) struct CapturedLogs {
    lines: Arc<Mutex<Vec<u8>>>,
    _subscriber: tracing::subscriber::DefaultGuard,
    // With one dispatch, the first thread to reach a callsite caches its
    // interest for all. A second keeps tracing asking each one.
    _second: tracing::Dispatch,
}

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLogs {
    pub(super) fn start(max: tracing::Level) -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(Arc::clone(&lines));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(max)
            .with_writer(move || writer.clone())
            .finish();
        Self {
            lines,
            _subscriber: tracing::subscriber::set_default(subscriber),
            _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
        }
    }

    pub(super) fn text(&self) -> String {
        String::from_utf8(self.lines.lock().unwrap().clone()).unwrap()
    }

    pub(super) fn assert_vocabulary(self, expected: &[&str], absent: &[&str]) {
        let log = self.text();
        let mut summaries = log
            .lines()
            .filter(|line| line.contains("dictation vocabulary summary"));
        let summary = summaries.next().unwrap_or_else(|| panic!("{log}"));
        assert!(summaries.next().is_none(), "{log}");
        for field in expected {
            assert!(
                summary.split_whitespace().any(|value| {
                    if field.ends_with('=') {
                        value.starts_with(field)
                    } else {
                        value == *field
                    }
                }),
                "{field} missing from {summary}"
            );
        }
        for value in absent {
            assert!(!summary.contains(value), "{value} leaked in {summary}");
        }
    }
}

/// Joins every `deliver:` entry into what the focused field ends up holding.
pub(super) fn delivered(log: &[String]) -> String {
    log.iter()
        .filter_map(|entry| entry.strip_prefix("deliver:"))
        .collect()
}

pub(super) fn streaming() -> DictationSettings {
    settings(DeliveryMode::Streaming, OutputMode::Insert)
}

/// Names each read takes from `read`, with no project.
pub(super) struct ReadNames<F>(pub(super) F);

impl<F: FnMut() -> Arc<VocabularyMatcher>> PressNames for ReadNames<F> {
    fn find(&mut self, _destination: Option<Destination>) {}

    fn names(&mut self) -> Arc<VocabularyMatcher> {
        (self.0)()
    }

    fn readiness(&self) -> Option<VocabularyReadiness> {
        None
    }

    fn finish(&mut self) -> VocabularyOutcome {
        VocabularyOutcome {
            project: None,
            lookup: VocabularyLookup::Off,
            readiness: None,
        }
    }
}

pub(super) fn listed(canonical: &str) -> Arc<VocabularyMatcher> {
    Arc::new(
        VocabularyMatcher::compile(
            &[aria_kit::transcription::layer::vocabulary::Term {
                canonical: canonical.into(),
                priority: 1,
            }],
            aria_kit::transcription::layer::vocabulary::PersonalRules::default(),
        )
        .unwrap(),
    )
}

pub(super) fn ghost_events() -> (
    DictationEventEmitter,
    std::sync::mpsc::Receiver<GhostSnapshot>,
) {
    let (send, receive) = std::sync::mpsc::channel();
    let events = DictationEventEmitter::forwarded_by(move |event| {
        if let DictationEvent::Ghost(ghost) = event {
            let _ = send.send(ghost);
        }
    });
    (events, receive)
}

/// Types the first `typed` segments, then fails with `refusal`.
pub(super) struct FailsAfter {
    pub(super) typed: usize,
    pub(super) refusal: fn() -> DeliveryError,
    pub(super) delivered: std::sync::atomic::AtomicUsize,
}

impl TextDelivery for FailsAfter {
    type Prepared = ();
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
        None
    }

    fn prepare(
        &self,
        _mode: OutputMode,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn finish(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
        Ok(aria_platform::delivery::Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: aria_platform::delivery::ReturnIntent,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        // Names no target process, so it never takes a Return.
        Err(DeliveryError::TargetUnavailable)
    }

    fn deliver_closing_space(
        &self,
        prepared: &Self::Prepared,
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.deliver(prepared, space, should_cancel).map(|_| ())
    }

    fn deliver(
        &self,
        _prepared: &(),
        _text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let delivered = self
            .delivered
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if delivered < self.typed {
            Ok(DeliveryOutcome::Inserted)
        } else {
            Err((self.refusal)())
        }
    }
}

pub(super) fn delivery_stages(
    stages: impl IntoIterator<Item = DictationStage>,
) -> Vec<DictationStage> {
    stages
        .into_iter()
        .filter(|stage| {
            matches!(
                stage,
                DictationStage::SegmentDelivered | DictationStage::SegmentQueued
            )
        })
        .collect()
}

/// Refuses as if focus moved on the calls in `away`, and types the rest.
#[derive(Default)]
pub(super) struct AwayFor {
    pub(super) away: &'static [usize],
    pub(super) calls: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) pending: Arc<std::sync::atomic::AtomicBool>,
}

impl TextDelivery for AwayFor {
    type Prepared = ();
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn insertion_pending(&self, _: &()) -> bool {
        self.pending.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
        None
    }

    fn prepare(
        &self,
        _mode: OutputMode,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Ok(())
    }

    fn finish(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
        Ok(aria_platform::delivery::Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: aria_platform::delivery::ReturnIntent,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        // Names no target process, so it never takes a Return.
        Err(DeliveryError::TargetUnavailable)
    }

    fn deliver_closing_space(
        &self,
        prepared: &Self::Prepared,
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.deliver(prepared, space, should_cancel).map(|_| ())
    }

    fn deliver(
        &self,
        _prepared: &(),
        _text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let call = self
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.away.contains(&call) {
            Err(DeliveryError::TargetChanged)
        } else {
            Ok(DeliveryOutcome::Inserted)
        }
    }
}

pub(super) fn segments(log: &CallLog) -> Vec<String> {
    log.entries()
        .into_iter()
        .filter(|entry| entry.starts_with("segment:"))
        .collect()
}

#[cfg(feature = "latency-bench")]
pub(super) mod marked {
    use std::sync::Mutex;

    const MARKED: &str = "latency_marks";

    static SEEN: Mutex<Vec<(tracing::span::Id, aria_kit::marks::Mark)>> = Mutex::new(Vec::new());

    struct MarkRecorder;

    impl<S> tracing_subscriber::Layer<S> for MarkRecorder
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            context: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let Some(span) = context
                .event_scope(event)
                .and_then(|scope| scope.from_root().find(|span| span.name() == MARKED))
            else {
                return;
            };
            let mark = aria_kit::marks::Mark::from_event(event)
                .expect("an emitter wrote every event on the marks target");
            SEEN.lock().unwrap().push((span.id(), mark));
        }
    }

    /// A thread-local subscriber misses decoder events. The global
    /// subscriber uses a separate span for each test.
    pub(in crate::dictation::pipeline) fn marks_of(
        act: impl FnOnce(),
    ) -> Vec<aria_kit::marks::Mark> {
        static INSTALLED: std::sync::Once = std::sync::Once::new();
        INSTALLED.call_once(|| {
            use tracing_subscriber::layer::SubscriberExt;
            let marks = tracing_subscriber::filter::filter_fn(|metadata| {
                metadata.target() == aria_kit::marks::TARGET || metadata.name() == MARKED
            });
            let subscriber = tracing_subscriber::registry()
                .with(tracing_subscriber::Layer::with_filter(MarkRecorder, marks));
            tracing::subscriber::set_global_default(subscriber)
                .expect("no other test installs a global subscriber");
        });
        let span = tracing::info_span!(MARKED);
        let id = span.id().expect("the global subscriber records the span");
        span.in_scope(act);
        let mut seen = SEEN.lock().unwrap();
        let (ours, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *seen)
            .into_iter()
            .partition(|(span, _)| *span == id);
        *seen = others;
        ours.into_iter().map(|(_, mark)| mark).collect()
    }
}
