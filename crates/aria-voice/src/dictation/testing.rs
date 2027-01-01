//! Spies and builders the dictation tests share.

use super::{
    Cursor, DeliveryMode, DictationError, DictationEventEmitter, DictationExecutor,
    DictationHistory, DictationResult, DictationSettings, EscapeRule, Executed, ExecutionControl,
    FinishedPress, HistoryRecord, RecordingId, ReturnOffer, StopMode, Transcribed, Utterance,
};
use crate::history::HistorySource;
use crate::stt::{Hypothesis, Language, Recognizer, Transcript, TranscriptionError};
use aria_kit::audio::{AutoStop, RecordingReader, SilenceDuration};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{Attachment, Caret, OperationSource, TimedWord};
use aria_kit::voice_activity::{VoiceActivityDetector, VoiceActivityError};
use aria_platform::delivery::{
    DeliveryError, DeliveryOutcome, Finished, OutputMode, Placement, Rect, ReturnIntent,
    TextDelivery,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// One ordered record of what every spy built from it saw, so a test can
/// assert that history heard a segment before the cursor typed it.
#[derive(Clone, Default)]
pub struct CallLog(Arc<Mutex<Vec<String>>>);

impl CallLog {
    pub(crate) fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }

    pub fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    pub fn history(&self) -> RecordingHistory {
        RecordingHistory { log: self.clone() }
    }

    pub fn cursor(&self) -> Cursor<RecordingDelivery> {
        Cursor::new(RecordingDelivery {
            log: self.clone(),
            fail: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn failing_cursor(&self) -> Cursor<RecordingDelivery> {
        Cursor::new(RecordingDelivery {
            log: self.clone(),
            fail: true,
        })
    }
}

/// Logs `engine:` for the serving engine, and `segment:` and `completed:`
/// for each utterance history receives.
pub struct RecordingHistory {
    log: CallLog,
}

impl DictationHistory for RecordingHistory {
    fn start(&mut self, _settings: &DictationSettings) {}

    fn segment(&mut self, utterance: Utterance<'_>) {
        let kind = match utterance.spacing.attachment {
            Attachment::Joined => "joined",
            Attachment::Spaced => "apart",
            Attachment::Auto => "segment",
        };
        self.log.push(format!("{kind}:{}", utterance.text));
    }

    fn completed(&mut self, utterance: Utterance<'_>) {
        let kind = match utterance.spacing.attachment {
            Attachment::Joined => "completed joined",
            Attachment::Spaced => "completed apart",
            Attachment::Auto => "completed",
        };
        self.log.push(format!("{kind}:{}", utterance.text));
    }

    fn served_by(&mut self, engine: &'static str) {
        self.log.push(format!("engine:{engine}"));
    }

    fn finish(
        &mut self,
        _recording: &mut RecordingReader,
        _press: FinishedPress<'_>,
    ) -> HistoryRecord {
        HistoryRecord::NotSaved
    }
}

#[cfg(test)]
type Answer = Result<(), DictationError>;

/// A delivery that takes every word and types none, unless a closure says
/// otherwise.
#[cfg(test)]
pub(crate) struct ScriptedDelivery {
    pub on_start: Box<dyn FnMut(Arc<ExecutionControl>) -> Answer + Send>,
    pub on_segment: Box<dyn FnMut(&str) -> Answer + Send>,
    pub on_completed: Box<dyn FnMut() -> Answer + Send>,
}

#[cfg(test)]
impl Default for ScriptedDelivery {
    fn default() -> Self {
        Self {
            on_start: Box::new(|_| Ok(())),
            on_segment: Box::new(|_| Ok(())),
            on_completed: Box::new(|| Ok(())),
        }
    }
}

#[cfg(test)]
impl super::DictationDelivery for ScriptedDelivery {
    type Error = DictationError;

    fn start(
        &mut self,
        _settings: &DictationSettings,
        control: &Arc<ExecutionControl>,
    ) -> Result<Option<aria_platform::delivery::Destination>, DictationError> {
        (self.on_start)(Arc::clone(control)).map(|()| None)
    }

    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
        (self.on_segment)(utterance.text)
    }

    fn completed(
        &mut self,
        _utterance: Utterance<'_>,
        _posted: &mut impl FnMut(super::Paced, super::Held),
    ) -> Result<(), DictationError> {
        (self.on_completed)()
    }

    fn typed(&self) -> Option<super::Typed> {
        None
    }

    fn target_application(&self) -> Option<super::TargetApplication> {
        None
    }

    fn finish(&mut self) -> Option<ReturnOffer> {
        None
    }

    fn interrupt(&mut self, _error: &DictationError) -> usize {
        0
    }
}

/// A field that reports `caret`, in the application `front`.
pub struct FieldWithText {
    pub delivery: RecordingDelivery,
    pub caret: Caret,
    pub front: Option<aria_platform::delivery::Application>,
}

impl FieldWithText {
    /// A field with no app in front, logging what it types to `log`.
    pub fn new(log: CallLog, caret: Caret) -> Self {
        Self {
            delivery: RecordingDelivery { log, fail: false },
            caret,
            front: None,
        }
    }
}

impl TextDelivery for FieldWithText {
    type Prepared = OutputMode;
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;

    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
        self.front.clone()
    }

    fn prepare(
        &self,
        mode: OutputMode,
        should_cancel: impl Fn() -> bool,
    ) -> Result<OutputMode, DeliveryError> {
        self.delivery.prepare(mode, should_cancel)
    }

    fn finish(
        &self,
        prepared: &OutputMode,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Finished, DeliveryError> {
        self.delivery.finish(prepared, should_cancel)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: ReturnIntent,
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
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        self.delivery
            .deliver_closing_space(prepared, space, should_cancel)
    }

    fn deliver(
        &self,
        prepared: &OutputMode,
        text: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        self.delivery.deliver(prepared, text, should_cancel)
    }

    fn caret(&self, _prepared: &OutputMode) -> Caret {
        self.caret
    }
}

/// The process `RecordingDelivery` types into.
pub const TYPED_PROCESS: u32 = 7;

/// Logs `prepare:`, `deliver:`, `submit`, and `return`. With `fail`,
/// delivery and submission report an unavailable target once logged.
pub struct RecordingDelivery {
    pub log: CallLog,
    pub fail: bool,
}

impl TextDelivery for RecordingDelivery {
    type Prepared = OutputMode;
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;

    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
        None
    }

    fn prepare(
        &self,
        mode: OutputMode,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<Self::Prepared, DeliveryError> {
        self.log.push(format!("prepare:{mode:?}"));
        Ok(mode)
    }

    fn finish(
        &self,
        prepared: &Self::Prepared,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Finished, DeliveryError> {
        if *prepared == OutputMode::InsertAndSubmit {
            if should_cancel() {
                return Err(DeliveryError::Cancelled);
            }
            self.log.push("submit".to_owned());
            if self.fail {
                return Err(DeliveryError::TargetUnavailable);
            }
            return Ok(Finished::Submitted);
        }
        Ok(Finished::Typed)
    }

    fn target_process(&self, prepared: &Self::Prepared) -> Option<u32> {
        (*prepared != OutputMode::Copy).then_some(TYPED_PROCESS)
    }

    fn return_support(&self, prepared: &Self::Prepared) -> aria_platform::delivery::ReturnSupport {
        if *prepared == OutputMode::Copy {
            aria_platform::delivery::ReturnSupport::Unavailable
        } else {
            aria_platform::delivery::ReturnSupport::OfferAndIntercept
        }
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        intent: ReturnIntent,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        self.log.push(
            match intent {
                ReturnIntent::Asked => "return",
                ReturnIntent::Automatic => "automatic return",
            }
            .to_owned(),
        );
        Ok(())
    }

    fn deliver_closing_space(
        &self,
        _prepared: &Self::Prepared,
        space: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.log.push(format!("space:{space}"));
        if self.fail {
            Err(DeliveryError::TargetUnavailable)
        } else {
            Ok(())
        }
    }

    fn deliver(
        &self,
        _prepared: &Self::Prepared,
        text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.log.push(format!("deliver:{text}"));
        if self.fail {
            Err(DeliveryError::TargetUnavailable)
        } else {
            Ok(DeliveryOutcome::Inserted)
        }
    }
}

#[cfg(feature = "latency-bench")]
pub use watch_log::{Seen, WatchLog};

#[cfg(feature = "latency-bench")]
mod watch_log {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use aria_platform::delivery::{DeliveryError, DeliveryOutcome};

    use super::super::{Attempt, DeliveryWatch, Placed};

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Seen {
        pub text: String,
        pub layout: Vec<Placed>,
        pub outcome: Result<DeliveryOutcome, String>,
    }

    #[derive(Default)]
    pub struct WatchLog {
        pub refusing: AtomicBool,
        clock: AtomicU64,
        admitted: Mutex<Vec<Option<u32>>>,
        seen: Mutex<Vec<Seen>>,
    }

    impl WatchLog {
        pub fn admitted(&self) -> Vec<Option<u32>> {
            self.admitted.lock().unwrap().clone()
        }

        pub fn seen(&self) -> Vec<Seen> {
            self.seen.lock().unwrap().clone()
        }
    }

    impl DeliveryWatch for WatchLog {
        fn admit(&self, process: Option<u32>) -> Result<(), DeliveryError> {
            self.admitted.lock().unwrap().push(process);
            if self.refusing.load(Ordering::SeqCst) {
                return Err(DeliveryError::TargetChanged);
            }
            Ok(())
        }

        fn now_ns(&self) -> u64 {
            self.clock.fetch_add(1, Ordering::SeqCst)
        }

        fn record(&self, attempt: Attempt<'_>) {
            assert!(attempt.started_ns < attempt.ended_ns, "{attempt:?}");
            self.seen.lock().unwrap().push(Seen {
                text: attempt.text.to_owned(),
                layout: attempt.layout.to_vec(),
                outcome: attempt.outcome.map_err(ToString::to_string),
            });
        }
    }
}

pub const PLACED: Rect = Rect {
    x: 100.0,
    y: 200.0,
    width: 1.0,
    height: 16.0,
};

/// Types everything and reports the caret at `PLACED`.
pub struct PlacedDelivery;

impl TextDelivery for PlacedDelivery {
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
    ) -> Result<Finished, DeliveryError> {
        Ok(Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: ReturnIntent,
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
        Ok(DeliveryOutcome::Inserted)
    }

    fn placement(&self, _prepared: &()) -> Option<Placement> {
        Some(Placement {
            caret: PLACED,
            field: None,
            font: None,
            line_start: None,
        })
    }
}

/// Like [`PlacedDelivery`], but paces streamed text and logs each post.
pub struct PacedDelivery {
    log: CallLog,
    pending: Option<Arc<AtomicBool>>,
    focused: Option<Arc<AtomicBool>>,
    caret: Caret,
}

impl PacedDelivery {
    pub fn new(log: CallLog) -> Self {
        Self {
            log,
            pending: None,
            focused: None,
            caret: Caret::default(),
        }
    }

    /// Marks each post pending until the caller clears `pending`.
    pub fn lagging(log: CallLog, pending: Arc<AtomicBool>) -> Self {
        Self {
            pending: Some(pending),
            ..Self::new(log)
        }
    }

    #[cfg(test)]
    pub(super) fn with_focus(mut self, focused: Arc<AtomicBool>) -> Self {
        self.focused = Some(focused);
        self
    }

    #[cfg(test)]
    pub(super) fn with_caret(mut self, caret: Caret) -> Self {
        self.caret = caret;
        self
    }
}

impl TextDelivery for PacedDelivery {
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
    ) -> Result<Finished, DeliveryError> {
        Ok(Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &Self::Prepared,
        _intent: ReturnIntent,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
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
        text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.log.push(format!("deliver:{text}"));
        if let Some(pending) = &self.pending {
            pending.store(true, Ordering::Relaxed);
        }
        Ok(DeliveryOutcome::Inserted)
    }

    fn insertion_pending(&self, _prepared: &()) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| pending.load(Ordering::Relaxed))
    }

    fn can_reuse_placement(&self, _prepared: &()) -> bool {
        self.focused
            .as_ref()
            .is_none_or(|focused| focused.load(Ordering::Relaxed))
    }

    fn paces(&self, _prepared: &()) -> Option<aria_platform::delivery::Input> {
        Some(aria_platform::delivery::Input::Field)
    }

    fn caret(&self, _prepared: &()) -> Caret {
        self.caret
    }

    fn prepared_caret(&self, _prepared: &()) -> Option<Caret> {
        Some(self.caret)
    }

    fn placement(&self, prepared: &()) -> Option<Placement> {
        if !self.can_reuse_placement(prepared) {
            return None;
        }
        PlacedDelivery.placement(prepared)
    }
}

/// Any nonzero sample is speech.
pub struct Loud;

impl VoiceActivityDetector for Loud {
    const FRAME_SAMPLES: usize = 4;

    fn probability(&mut self, frame: &[i16]) -> Result<f32, VoiceActivityError> {
        Ok(if frame.iter().any(|&sample| sample != 0) {
            1.0
        } else {
            0.0
        })
    }
}

/// An engine that decodes whole audio by calling its closure.
pub struct Hypotheses<F>(pub F)
where
    F: Fn(&[f32]) -> Result<Hypothesis, TranscriptionError> + Send + Sync + 'static;

impl<F> Recognizer for Hypotheses<F>
where
    F: Fn(&[f32]) -> Result<Hypothesis, TranscriptionError> + Send + Sync + 'static,
{
    fn validate_language(&self, _: &Language, _: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        _: &Language,
        _: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        (self.0)(samples)
    }
}

/// An engine that hands every decode to the operation its closure opens.
pub struct Operations<F>(pub F)
where
    F: Fn(&CancelToken) -> OperationSource + Send + Sync + 'static;

impl<F> Recognizer for Operations<F>
where
    F: Fn(&CancelToken) -> OperationSource + Send + Sync + 'static,
{
    fn validate_language(&self, _: &Language, _: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn recognize_with(
        &self,
        _: &[f32],
        _: &Language,
        _: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        panic!("the delegated operation owns decoding")
    }

    fn open_operation(
        &self,
        _: &Language,
        _: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        Ok(Some((self.0)(cancel)))
    }
}

/// `text` with each word timed by one `(start, end)` pair, in seconds.
pub fn timed(text: &str, words: &[(f32, f32)]) -> Hypothesis {
    let words = words
        .iter()
        .map(|&(start, end)| TimedWord { start, end })
        .collect();
    Hypothesis::with_words(text, words)
}

/// A manual-stop press in automatic language with history on and Return
/// sending. Every other optional behavior is off.
pub fn settings(delivery_mode: DeliveryMode, output_mode: OutputMode) -> DictationSettings {
    DictationSettings {
        source: HistorySource::Local,
        history_enabled: true,
        history_keep_audio: false,
        stats_enabled: false,
        mute_sound: false,
        return_sends: true,
        stt_language: Language::ENGLISH,
        output_mode,
        delivery_mode,
        stop_mode: StopMode::Manual,
        inputs: aria_kit::audio::Inputs::Any,
        silence_duration: SilenceDuration::default(),
        auto_stop: None,
        own_voice_only: false,
        cleanup: Default::default(),
        project: crate::dictation::ProjectLookup::Off,
        route: crate::dictation::TranscriptRoute::Deliver,
        application: None,
        target: aria_platform::delivery::TargetPolicy::default(),
    }
}

/// A Return offer into `application` that runs `press` in place of the
/// cursor's checked one.
pub fn return_offer(
    application: Option<aria_platform::delivery::Application>,
    press: impl FnOnce(ReturnIntent, &CancelToken) -> Result<(), DeliveryError> + Send + 'static,
) -> ReturnOffer {
    ReturnOffer::new(application, press)
}

/// How long a test waits for a scripted press to reach its next edge.
pub const EDGE_WAIT: Duration = Duration::from_secs(5);
/// What every scripted press hears.
pub const HEARD: &str = "heard";

/// A moment in a scripted press.
#[derive(Debug, PartialEq)]
pub enum Edge {
    Recording(RecordingId),
    Stopped,
    Cancelled,
}

/// Records until a stop or a cancel, reports each edge, and hears `HEARD`.
pub struct RecordsUntilStopped {
    edges: Mutex<mpsc::Sender<Edge>>,
}

impl RecordsUntilStopped {
    pub fn new() -> (Self, mpsc::Receiver<Edge>) {
        let (edges, received) = mpsc::channel();
        let executor = Self {
            edges: Mutex::new(edges),
        };
        (executor, received)
    }

    fn report(&self, edge: Edge) {
        // A test that stopped listening has its answer already.
        let _ = self.edges.lock().expect("the edge sender").send(edge);
    }
}

impl DictationExecutor for RecordsUntilStopped {
    fn execute(
        &self,
        settings: DictationSettings,
        _audio: super::PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        let recording = control.start_recording(
            aria_settings::DeliveryMode::Complete,
            settings.route,
            events,
        )?;
        self.report(Edge::Recording(control.recording_id()));
        while !recording.should_stop() {
            std::thread::sleep(Duration::from_millis(5));
        }
        if control.is_cancelled() {
            self.report(Edge::Cancelled);
            return Err(DictationError::Cancelled);
        }
        self.report(Edge::Stopped);
        Ok(Executed {
            result: DictationResult {
                text: HEARD.to_owned(),
                own_voice: false,
            },
            return_offer: None,
            delivered: None,
        })
    }

    fn transcribe(
        &self,
        _recording: &mut RecordingReader,
        _language: &Language,
        _own_voice_only: bool,
        _project: Option<&aria_settings::Directory>,
        _cleanup: &super::Cleanup,
        _cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        Ok(Transcribed {
            transcript: Transcript::new(HEARD).map_err(DictationError::Transcription)?,
            engine: "test",
        })
    }
}

pub struct CrashesAfterRecording;

impl DictationExecutor for CrashesAfterRecording {
    fn execute(
        &self,
        settings: DictationSettings,
        _audio: super::PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        let recording = control.start_recording(
            aria_settings::DeliveryMode::Complete,
            settings.route,
            events,
        )?;
        // Only a polled capture announces `Transcribing` when it ends.
        let _polled = recording.should_stop();
        drop(recording);
        panic!("the executor crashed");
    }

    fn transcribe(
        &self,
        _recording: &mut RecordingReader,
        _language: &Language,
        _own_voice_only: bool,
        _project: Option<&aria_settings::Directory>,
        _cleanup: &super::Cleanup,
        _cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        panic!("the executor crashed");
    }
}

/// Records the auto-stop and Escape rule each press runs with, then
/// ends the press with no speech.
#[derive(Clone, Default)]
pub struct PressSpy(Arc<Mutex<Vec<PressRun>>>);

/// The auto-stop and Escape rule one press ran with.
pub type PressRun = (Option<AutoStop>, EscapeRule);

impl PressSpy {
    pub fn runs(&self) -> Vec<PressRun> {
        self.0.lock().unwrap().clone()
    }
}

impl DictationExecutor for PressSpy {
    fn execute(
        &self,
        settings: DictationSettings,
        _audio: super::PressAudio,
        control: &Arc<ExecutionControl>,
        _events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        self.0
            .lock()
            .unwrap()
            .push((settings.auto_stop, control.escape()));
        Err(DictationError::NoSpeech)
    }

    fn transcribe(
        &self,
        _recording: &mut RecordingReader,
        _language: &Language,
        _own_voice_only: bool,
        _project: Option<&aria_settings::Directory>,
        _cleanup: &super::Cleanup,
        _cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        panic!("a press never retries history");
    }
}

pub fn recording_started(edges: &mpsc::Receiver<Edge>) -> RecordingId {
    match edges.recv_timeout(EDGE_WAIT).expect("a press records") {
        Edge::Recording(id) => id,
        other => panic!("expected a recording, got {other:?}"),
    }
}

/// Builds an active dictation in a chosen state, for code that only reads
/// one, such as the key router.
pub struct ActiveDictationBuilder {
    recording: bool,
    target_process: Option<u32>,
    escape: super::EscapeRule,
    cancelled: bool,
    out_of_time: bool,
}

/// Keeps what the built dictation's state rests on alive: dropping it ends
/// the recording and the typing.
pub struct BuiltDictation {
    pub dictation: super::ActiveDictation,
    _recording: Option<super::execution::RecordingGuard>,
    _armed: Option<super::execution::ArmedReturn>,
}

impl Default for ActiveDictationBuilder {
    fn default() -> Self {
        Self {
            recording: false,
            target_process: None,
            escape: super::EscapeRule::Passes,
            cancelled: false,
            out_of_time: false,
        }
    }
}

impl ActiveDictationBuilder {
    pub fn with_recording(mut self) -> Self {
        self.recording = true;
        self
    }

    pub fn with_target_process(mut self, process: u32) -> Self {
        self.target_process = Some(process);
        self
    }

    pub fn with_escape_cancels(mut self) -> Self {
        self.escape = super::EscapeRule::Cancels;
        self
    }

    pub fn with_cancellation(mut self) -> Self {
        self.cancelled = true;
        self
    }

    pub fn with_deadline_passed(mut self) -> Self {
        self.out_of_time = true;
        self
    }

    pub fn build(self) -> BuiltDictation {
        let cancellation = CancelToken::new();
        let overall = if self.out_of_time {
            Duration::from_millis(1)
        } else {
            Duration::from_secs(5)
        };
        let control =
            ExecutionControl::for_test_lasting(self.escape, cancellation.clone(), overall);
        let recording = self.recording.then(|| {
            control
                .start_recording(
                    DeliveryMode::Streaming,
                    super::TranscriptRoute::Deliver,
                    &DictationEventEmitter::unsubscribed(),
                )
                .expect("recording starts")
        });
        let armed = self.target_process.map(|process| {
            control.arm_return(process, aria_platform::delivery::TargetFocus::Ready)
        });
        if self.cancelled {
            cancellation.cancel();
        }
        if self.out_of_time {
            std::thread::sleep(Duration::from_millis(2));
        }
        BuiltDictation {
            dictation: super::ActiveDictation::new(control),
            _recording: recording,
            _armed: armed,
        }
    }
}

#[cfg(test)]
pub(crate) struct FinalLayer<F>(pub(crate) F);

#[cfg(test)]
impl<F> aria_kit::transcription::layer::Layer for FinalLayer<F>
where
    F: Fn(&mut String, &CancelToken) -> Result<(), TranscriptionError> + Send + Sync,
{
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        (self.0)(text, cancel)
    }
}
