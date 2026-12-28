use std::sync::{Arc, Mutex};
use std::time::Duration;

use aria_kit::audio::{
    AudioCapture, CaptureError, Recording, RecordingMode, RecordingReader, ReplayPace, Source,
    StopSignal, WavReplayCapture, canonical_fixture,
};
use aria_kit::cancel::CancelToken;
use aria_kit::segmentation::Segmenter;
use aria_kit::speaker::Embedder;
use aria_kit::transcription::layer::Layer;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_kit::transcription::{FavoredWords, Heard};
use aria_kit::voice_activity::VoiceActivityDetector;
use aria_platform::delivery::{
    DeliveryError, DeliveryOutcome, Destination, OutputMode, TextDelivery,
};

use super::DictationPipeline;
use crate::dictation::testing::{CallLog, settings};
use crate::dictation::{
    CaptionSnapshot, Cleanup, DeliveryMode, DictationDelivery, DictationError, DictationEvent,
    DictationEventEmitter, DictationHistory, DictationResult, DictationSettings, DictationStage,
    ExecutionControl, FixedNames, GhostSnapshot, PressAudio, PressNames, Transcribed,
    VocabularyLookup, VocabularyOutcome, VocabularyReadiness,
};
use crate::stt::{
    ChunkStream, Emitted, Hypothesis, Language, Mode, Recognizer, Transcription, TranscriptionError,
};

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

pub(super) fn capture() -> (tempfile::TempDir, WavReplayCapture) {
    replay(canonical_fixture)
}

pub(super) fn replay(
    fixture: impl FnOnce(&std::path::Path) -> std::path::PathBuf,
) -> (tempfile::TempDir, WavReplayCapture) {
    let directory = tempfile::tempdir().expect("test directory is created");
    let fixture = fixture(directory.path());
    let capture = WavReplayCapture::new(Duration::from_secs(10), &fixture, ReplayPace::Immediate)
        .expect("fixture is replayable");
    (directory, capture)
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

impl<C, V, E, G, T, M: Mode, L: Layer, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H>
where
    V: VoiceActivityDetector,
    E: Embedder,
    G: Segmenter,
    T: Recognizer,
{
    /// Transcribes `recording` in automatic language, with no vocabulary
    /// and no cleanup.
    pub(super) fn transcribed(
        &self,
        recording: &mut RecordingReader,
        own_voice_only: bool,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.transcribe(
            recording,
            &Language::Automatic,
            own_voice_only,
            None,
            &FavoredWords::default(),
            &Cleanup::default(),
            "test",
            cancel,
        )
    }
}

impl<C, V, E, G, T, M, L, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H>
where
    C: AudioCapture,
    V: VoiceActivityDetector + Send,
    E: Embedder + Send,
    G: Segmenter + Send,
    T: Recognizer,
    M: Mode,
    D: DictationDelivery,
    H: DictationHistory,
    L: Layer,
{
    /// One manual-stop press that nothing observes or corrects.
    pub(super) fn run(
        &self,
        settings: DictationSettings,
    ) -> Result<DictationResult, DictationError> {
        self.run_observed(settings, &DictationEventEmitter::unsubscribed())
    }

    pub(super) fn run_observed(
        &self,
        settings: DictationSettings,
        events: &DictationEventEmitter,
    ) -> Result<DictationResult, DictationError> {
        self.execute(
            settings,
            PressAudio::Captured,
            &ExecutionControl::for_test(),
            events,
            &mut FixedNames(Arc::default()),
        )
        .map(|executed| executed.result)
    }
}

/// What is heard in a short loud recording when the engine answers
/// `text`.
pub(super) fn heard(text: &'static str) -> Heard {
    let transcription = Transcription::complete(Answering(text));
    let mut operation = transcription.start(&Language::Automatic).unwrap();
    let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
    aria_kit::transcription::next_heard(&mut operation, &mut recording)
        .unwrap()
        .unwrap()
}

pub(super) struct CapturedLogs {
    pub(super) lines: Arc<Mutex<Vec<u8>>>,
    pub(super) _subscriber: tracing::subscriber::DefaultGuard,
    // With one dispatch, the first thread to reach a callsite caches its
    // interest for all. A second keeps tracing asking each one.
    pub(super) _second: tracing::Dispatch,
}

#[derive(Clone)]
pub(super) struct LogWriter(pub(super) Arc<Mutex<Vec<u8>>>);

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

/// A recording of `samples`, finished before the press reads it.
pub(super) struct Finished(pub(super) Vec<f32>);

impl AudioCapture for Finished {
    fn start(
        &self,
        _mode: RecordingMode,
        _source: Source,
        _stop: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        let (recording, mut writer) = Recording::open();
        writer.push(&self.0);
        writer.finish();
        Ok(recording)
    }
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
