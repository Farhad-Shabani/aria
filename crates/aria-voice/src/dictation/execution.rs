use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use aria_kit::cancel::{CancelToken, Deadline};

use crate::microphone::{Admitted, Claim, Gate, PushedAdmitted};
use crate::stt::{Language, Transcript, TranscriptionError};
use aria_kit::audio::{
    CaptureError, Inputs, LengthError, PushedFeed, RecordingReader, Source, canonical_duration,
};
use aria_platform::delivery::TargetFocus;
use aria_primitives::error_chain;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{DeliveryMode, MAX_DICTATION_TIMEOUT};

#[cfg(target_os = "macos")]
use super::output::{OutputMute, OutputSlot};
use super::undo::{Undo, UndoTracker};

use super::{
    Cleanup, Delivered, DictationEventEmitter, DictationOutcome, DictationResult,
    DictationSettings, DictationStage, RecordingDevice, RecordingId, RecordingOrigin, ReturnOffer,
    SoundMuting, StopMode, TranscriptRoute,
};

/// What a recording said, and the engine that heard it.
pub struct Transcribed {
    pub transcript: Transcript,
    pub engine: &'static str,
}

/// How a press ended, and the Return it offers. A watch press that typed
/// its text into a chat can also carry a Return to send it.
#[derive(Debug)]
pub struct Executed {
    pub result: DictationResult,
    /// Return after the text. Only a pushed press keeps it: the person at
    /// the keyboard has their own Return key.
    pub return_offer: Option<ReturnOffer>,
    /// Where the text went, and how many words went there. `None` for a
    /// press that asked only for its text.
    pub delivered: Option<Delivered>,
}

/// Where one press reads its audio. A key press is `Captured`: the Mac's
/// microphone or the attached iPhone records it. A phone or watch tap is
/// `Pushed` and reads what that device sends.
#[derive(Debug)]
pub enum PressAudio {
    /// The executor's own capture, from the inputs the settings allow.
    Captured,
    /// Audio the phone or watch that started the press pushes in as it
    /// records.
    Pushed(PushedFeed),
}

impl PressAudio {
    /// The source the capture records from, which chooses its microphone.
    pub(crate) fn source(self, inputs: Inputs) -> Source {
        match self {
            Self::Captured => Source::Microphone(inputs),
            Self::Pushed(feed) => Source::Pushed(feed),
        }
    }
}

pub trait DictationExecutor: Send + Sync + 'static {
    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError>;

    /// Hears a recording that a phone or watch on the LAN captured, through the
    /// engine this executor already holds. The caller brings the audio and
    /// takes the text.
    ///
    /// Applies the same speaker filtering as local dictation when enabled.
    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&aria_settings::Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError>;

    /// Loads the voice models an owner-only press needs, so its first one
    /// doesn't wait. Blocks until they load. The default does nothing.
    fn preload_voices(&self) {}

    /// Drops lazily loaded voice models so they reload on the next owner-only
    /// press. The default does nothing.
    fn unload_voices(&self) {}

    /// Accepts or refuses a press before it records. A refusal means the
    /// speech model can't serve it, so nobody speaks into a recording that
    /// can't become text, and may start the work that lets a later press
    /// through. A model still loading accepts: its press records and waits
    /// for it. The default accepts every press.
    fn accept_press(&self) -> Result<(), DictationError> {
        Ok(())
    }
}

impl<E: DictationExecutor + ?Sized> DictationExecutor for Box<E> {
    fn execute(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        (**self).execute(settings, audio, control, events)
    }

    fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&aria_settings::Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        (**self).transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }

    fn preload_voices(&self) {
        (**self).preload_voices();
    }

    fn unload_voices(&self) {
        (**self).unload_voices();
    }

    fn accept_press(&self) -> Result<(), DictationError> {
        (**self).accept_press()
    }
}

/// Immutable policy applied to every execution admitted by a dictation coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationPolicy {
    overall_timeout: Duration,
}

impl DictationPolicy {
    pub fn new(overall_timeout: Duration) -> Result<Self, DictationPolicyError> {
        if overall_timeout.is_zero() || overall_timeout > MAX_DICTATION_TIMEOUT {
            return Err(DictationPolicyError::InvalidOverallTimeout {
                actual: overall_timeout,
                maximum: MAX_DICTATION_TIMEOUT,
            });
        }
        Ok(Self { overall_timeout })
    }

    fn deadline(self) -> Deadline {
        Deadline::after(self.overall_timeout)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DictationPolicyError {
    #[error(
        "overall dictation timeout must be greater than zero and at most {maximum:?}; got {actual:?}"
    )]
    InvalidOverallTimeout { actual: Duration, maximum: Duration },
}

// Several variants restate what a stage below already reported. That is
// deliberate. `status` and the RPC error code are derived from this enum, so a
// fault a client must distinguish needs its own variant here.
#[derive(Debug, thiserror::Error)]
pub enum DictationError {
    #[error("another dictation operation is already active")]
    Busy,

    #[error("recording has already started for this dictation execution")]
    RecordingAlreadyStarted,

    #[error("a transcript handed back can't stream")]
    StreamingDeliveryUnavailable,

    #[error("dictation execution was cancelled")]
    Cancelled,

    #[error("dictation execution exceeded its overall timeout of {0:?}")]
    OverallTimeout(std::time::Duration),

    #[error("recording exceeded its timeout of {0:?}")]
    RecordingTimeout(std::time::Duration),

    #[error("text delivery exceeded its timeout of {0:?}")]
    DeliveryTimeout(std::time::Duration),

    #[error("text delivery target changed before insertion")]
    DeliveryTargetChanged,

    #[error("typing stopped partway because focus moved")]
    DeliveryInterrupted,

    #[error("Aria is switched off in the app in front")]
    ApplicationExcluded,

    #[error("no text field has focus in the app in front")]
    NoTextField,

    #[error("audio capture failed: {0}")]
    Capture(#[source] aria_kit::audio::CaptureError),

    #[error("no speech was detected")]
    NoSpeech,

    #[error("speaker processing failed: {0}")]
    Speaker(#[source] crate::hearing::TrackingError),

    #[error("the speech model failed to load")]
    SpeechModelUnavailable,

    #[error("the transcription contains unresolved speech")]
    TranscriptionIncomplete(#[source] crate::stt::Incomplete),

    #[error("the whole-recording decode exceeded its {0:?} budget")]
    TranscriptionTimeout(Duration),

    #[error("transcription failed: {0}")]
    Transcription(#[source] crate::stt::TranscriptionError),

    #[error("text delivery failed: {0}")]
    Delivery(#[source] aria_platform::delivery::DeliveryError),

    #[error("the dictation crashed")]
    Crashed,
}

impl From<aria_platform::delivery::DeliveryError> for DictationError {
    fn from(error: aria_platform::delivery::DeliveryError) -> Self {
        use aria_platform::delivery::DeliveryError;
        match error {
            DeliveryError::Timeout(timeout) => Self::DeliveryTimeout(timeout),
            DeliveryError::Cancelled => Self::Cancelled,
            DeliveryError::TargetChanged
            | DeliveryError::CaretMoved
            | DeliveryError::TextSelected
            | DeliveryError::TargetUnverified => Self::DeliveryTargetChanged,
            DeliveryError::ApplicationExcluded => Self::ApplicationExcluded,
            DeliveryError::NoTextField => Self::NoTextField,
            error => Self::Delivery(error),
        }
    }
}

/// What a fault below means for the press, before the press's own cancel
/// and deadline are taken into account.
impl From<TranscriptionError> for DictationError {
    fn from(error: TranscriptionError) -> Self {
        match error {
            TranscriptionError::Cancelled => Self::Cancelled,
            TranscriptionError::NoSpeech => Self::NoSpeech,
            TranscriptionError::ModelUnavailable => Self::SpeechModelUnavailable,
            TranscriptionError::Capture(error) => error.into(),
            TranscriptionError::Incomplete(incomplete) => Self::TranscriptionIncomplete(incomplete),
            error => Self::Transcription(error),
        }
    }
}

impl From<crate::hearing::TrackingError> for DictationError {
    fn from(error: crate::hearing::TrackingError) -> Self {
        match error {
            crate::hearing::TrackingError::Cancelled => Self::Cancelled,
            error => Self::Speaker(error),
        }
    }
}

impl From<crate::hearing::HearingError> for DictationError {
    fn from(error: crate::hearing::HearingError) -> Self {
        match error {
            crate::hearing::HearingError::Transcription(error) => error.into(),
            crate::hearing::HearingError::Tracking(error) => error.into(),
        }
    }
}

impl From<CaptureError> for DictationError {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::DeadlineExceeded(timeout) => Self::RecordingTimeout(timeout),
            CaptureError::Length(LengthError::LimitExceeded {
                maximum_samples, ..
            }) => Self::RecordingTimeout(canonical_duration(maximum_samples)),
            CaptureError::NoSpeech(_timeout) => Self::NoSpeech,
            error => Self::Capture(error),
        }
    }
}

impl From<&DictationError> for RpcErrorCode {
    fn from(error: &DictationError) -> Self {
        match error {
            DictationError::Busy => Self::Busy,
            DictationError::RecordingAlreadyStarted | DictationError::Crashed => Self::Internal,
            DictationError::StreamingDeliveryUnavailable => Self::InvalidRequest,
            DictationError::Cancelled => Self::Cancelled,
            DictationError::OverallTimeout(_) => Self::OverallTimeout,
            DictationError::RecordingTimeout(_) => Self::RecordingTimeout,
            DictationError::DeliveryTimeout(_) => Self::DeliveryTimeout,
            DictationError::DeliveryTargetChanged => Self::DeliveryTargetChanged,
            DictationError::DeliveryInterrupted => Self::DeliveryInterrupted,
            DictationError::ApplicationExcluded => Self::ApplicationExcluded,
            DictationError::NoTextField => Self::NoTextField,
            DictationError::Capture(CaptureError::PushedUnsupported) => Self::Unsupported,
            DictationError::Capture(_) => Self::CaptureFailed,
            DictationError::NoSpeech => Self::NoSpeech,
            DictationError::SpeechModelUnavailable => Self::SpeechModelUnavailable,
            DictationError::TranscriptionIncomplete(_) => Self::TranscriptionIncomplete,
            DictationError::Transcription(_)
            | DictationError::TranscriptionTimeout(_)
            | DictationError::Speaker(_) => Self::TranscriptionFailed,
            DictationError::Delivery(_) => Self::DeliveryFailed,
        }
    }
}

impl DictationError {
    pub fn status(&self) -> &'static str {
        RpcErrorCode::from(self).label()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum RecordingState {
    NotStarted,
    Recording,
    StopRequested,
    Finished,
}

/// Whether a Return the person presses belongs to this dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum ReturnState {
    /// Nothing is typing into an app, so Return reaches it.
    Unarmed,
    /// Text is still coming. Holds Return unless a blocker lets it pass.
    Armed,
    /// The person pressed Return; it goes to the app after the text.
    Taken,
    /// Typing ended and the taken Return reached the app.
    Pressed,
    /// Typing ended and a Return owed after the text went unpressed. That is
    /// the person's taken Return, or the one insert and press Return sends.
    /// The person hears of it.
    Dropped,
}

const RETURN_PHASE_MASK: u64 = 0b111;
const RETURN_DELIVERY_BLOCKED: u64 = 1 << 3;
const RETURN_FOCUS_BLOCKED: u64 = 1 << 4;
/// Still taken, so a second Return joins it, but never pressed.
const RETURN_GIVEN_UP: u64 = 1 << 5;
const RETURN_EPOCH_SHIFT: u32 = 8;

/// The epoch rejects stale focus reads started before arming or a confirming post.
#[derive(Clone, Copy)]
struct ReturnWord(u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FocusEpoch(u64);

impl ReturnWord {
    fn phase(self) -> ReturnState {
        match (self.0 & RETURN_PHASE_MASK) as u8 {
            x if x == ReturnState::Armed as u8 => ReturnState::Armed,
            x if x == ReturnState::Taken as u8 => ReturnState::Taken,
            x if x == ReturnState::Pressed as u8 => ReturnState::Pressed,
            x if x == ReturnState::Dropped as u8 => ReturnState::Dropped,
            _ => ReturnState::Unarmed,
        }
    }

    fn epoch(self) -> FocusEpoch {
        FocusEpoch(self.0 >> RETURN_EPOCH_SHIFT)
    }

    fn is_taking(self) -> bool {
        self.phase() == ReturnState::Armed
            && self.0 & (RETURN_DELIVERY_BLOCKED | RETURN_FOCUS_BLOCKED) == 0
    }

    fn exposes_target(self) -> bool {
        self.is_taking() || self.phase() == ReturnState::Taken
    }

    fn hold_for_person(self) -> Self {
        Self(self.0 | RETURN_DELIVERY_BLOCKED)
    }

    fn is_focus_blocked(self) -> bool {
        self.0 & RETURN_FOCUS_BLOCKED != 0
    }

    fn with_focus_blocked(self, blocked: bool) -> Self {
        if blocked {
            Self(self.0 | RETURN_FOCUS_BLOCKED)
        } else {
            Self(self.0 & !RETURN_FOCUS_BLOCKED)
        }
    }

    fn cleared(self, phase: ReturnState) -> Self {
        Self(
            (self.0
                & !(RETURN_PHASE_MASK
                    | RETURN_DELIVERY_BLOCKED
                    | RETURN_FOCUS_BLOCKED
                    | RETURN_GIVEN_UP))
                | phase as u64,
        )
    }

    fn next_epoch(self) -> Self {
        let epoch = self.epoch().0.wrapping_add(1);
        Self((epoch << RETURN_EPOCH_SHIFT) | (self.0 & ((1 << RETURN_EPOCH_SHIFT) - 1)))
    }
}

/// Whether the person's Escape or the pipeline's result settled the
/// dictation first. One value, so a late Escape never cancels a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Settlement {
    Open,
    Cancelled,
    Finished,
}

/// How long a terminal stage waits for capture to let go before it goes out
/// anyway. Capture polls its stop every chunk, so this is only ever a
/// backstop against a wedged worker.
const CAPTURE_RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
const CAPTURE_RELEASE_POLL: Duration = Duration::from_millis(5);

/// Whether a bare Escape cancels the dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeRule {
    /// No client owns it: the Aria key or the wake word started it.
    Cancels,
    /// The client that asked for it owns Escape, as the terminal does.
    Passes,
}

/// Process-local control signals for one dictation execution.
#[derive(Debug)]
pub struct ExecutionControl {
    pub(super) undo: std::sync::OnceLock<Arc<Undo>>,
    id: RecordingId,
    origin: RecordingOrigin,
    pub(super) escape: EscapeRule,
    /// The caller's cancellation. The dictation never fires it.
    caller: CancelToken,
    /// The person's Escape, raced against the result. `is_cancelled` reads
    /// it with `caller`.
    settlement: AtomicU8,
    deadline: Deadline,
    recording_state: AtomicU8,
    return_state: AtomicU64,
    /// The process the armed text types into: only a Return pressed there
    /// would cut it short.
    target_process: AtomicU32,
    /// Set by the first poll of the stop signal, which only a live capture
    /// makes. A scope that was never polled never captured anything.
    capture_polled: AtomicBool,
    /// Set when the terminal stage stopped waiting for capture, so the
    /// scope's late end says nothing after it.
    capture_abandoned: AtomicBool,
    terminal_announced: AtomicBool,
    watch_wake: (std::sync::Mutex<u64>, std::sync::Condvar),
    #[cfg(target_os = "macos")]
    sound_muting: SoundMuting,
    #[cfg(target_os = "macos")]
    acquire_mute: fn(Option<&str>) -> Option<OutputMute>,
    #[cfg(target_os = "macos")]
    call_app: CallApp,
    #[cfg(target_os = "macos")]
    output: Arc<std::sync::Mutex<OutputSlot>>,
}

impl ExecutionControl {
    fn new(
        id: RecordingId,
        origin: RecordingOrigin,
        escape: EscapeRule,
        cancellation: CancelToken,
        deadline: Deadline,
        _sound_muting: SoundMuting,
    ) -> Self {
        Self {
            undo: Default::default(),
            id,
            origin,
            escape,
            caller: cancellation,
            settlement: AtomicU8::new(Settlement::Open as u8),
            deadline,
            recording_state: AtomicU8::new(RecordingState::NotStarted as u8),
            return_state: AtomicU64::new(ReturnState::Unarmed as u64),
            target_process: AtomicU32::new(0),
            capture_polled: AtomicBool::new(false),
            capture_abandoned: AtomicBool::new(false),
            terminal_announced: AtomicBool::new(false),
            watch_wake: (std::sync::Mutex::new(0), std::sync::Condvar::new()),
            #[cfg(target_os = "macos")]
            sound_muting: _sound_muting,
            #[cfg(target_os = "macos")]
            acquire_mute: OutputMute::acquire,
            #[cfg(target_os = "macos")]
            call_app: CallApp::default(),
            #[cfg(target_os = "macos")]
            output: Arc::default(),
        }
    }

    /// A press no person drives, such as a replay: no Escape of theirs
    /// cancels it, and it mutes no other app.
    pub fn unattended(policy: DictationPolicy) -> Arc<Self> {
        Arc::new(Self::new(
            RecordingId(0),
            RecordingOrigin::Local,
            EscapeRule::Passes,
            CancelToken::new(),
            policy.deadline(),
            SoundMuting::Never,
        ))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn for_test() -> Arc<Self> {
        Self::for_test_with_cancellation(CancelToken::new())
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn for_test_with_cancellation(cancellation: CancelToken) -> Arc<Self> {
        Self::for_test_lasting(EscapeRule::Passes, cancellation, Duration::from_secs(5))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub(crate) fn for_test_lasting(
        escape: EscapeRule,
        cancellation: CancelToken,
        overall: Duration,
    ) -> Arc<Self> {
        let policy = DictationPolicy::new(overall).expect("test policy is valid");
        Arc::new(Self::new(
            RecordingId(0),
            RecordingOrigin::Local,
            escape,
            cancellation,
            policy.deadline(),
            SoundMuting::Never,
        ))
    }

    #[cfg(test)]
    pub(crate) fn for_test_remote(device: RecordingDevice) -> Arc<Self> {
        Arc::new(Self::new(
            RecordingId(0),
            RecordingOrigin::Remote(Some(device)),
            EscapeRule::Cancels,
            CancelToken::new(),
            Deadline::never(),
            SoundMuting::Never,
        ))
    }

    pub(crate) fn recording_id(&self) -> RecordingId {
        self.id
    }

    pub(crate) fn origin(&self) -> RecordingOrigin {
        self.origin
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn escape(&self) -> EscapeRule {
        self.escape
    }

    /// Whether the operation was cancelled, by its caller or by the
    /// person's Escape.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.caller.is_cancelled()
            || self.settlement.load(Ordering::Acquire) == Settlement::Cancelled as u8
    }

    pub(super) fn is_open(&self) -> bool {
        self.settlement.load(Ordering::Acquire) == Settlement::Open as u8
            && !self.caller.is_cancelled()
            && !self.deadline_expired()
    }

    /// Abandons the dictation. False when it was already ending, or its
    /// result was in.
    pub(crate) fn cancel(&self) -> bool {
        !self.should_stop() && self.settle(Settlement::Cancelled)
    }

    /// Runs `work`. A crash in it ends the press as any failure does, or as
    /// the cancellation the person had already asked for.
    pub(crate) fn catching_crash<T>(
        &self,
        work: impl FnOnce() -> Result<T, DictationError>,
    ) -> Result<T, DictationError> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|_crash| {
            Err(if self.is_cancelled() {
                DictationError::Cancelled
            } else {
                DictationError::Crashed
            })
        })
    }

    /// Settles the dictation with its result. False when Escape cancelled
    /// it first: the result is then dropped.
    pub(crate) fn finish(&self) -> bool {
        if !self.settle(Settlement::Finished) {
            return false;
        }
        if let Some(undo) = self.undo.get() {
            undo.discard();
        }
        true
    }

    fn settle(&self, settlement: Settlement) -> bool {
        let settled = self
            .settlement
            .compare_exchange(
                Settlement::Open as u8,
                settlement as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if settled {
            self.notify_watch();
        }
        settled
    }

    pub(super) fn notify_watch(&self) {
        let (lock, changed) = &self.watch_wake;
        let mut version = lock.lock().unwrap_or_else(|p| p.into_inner());
        *version = version.wrapping_add(1);
        changed.notify_all();
    }

    pub(super) fn watch_version(&self) -> u64 {
        *self.watch_wake.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn wait_watch(&self, seen: u64, timeout: Option<Duration>) -> u64 {
        let (lock, changed) = &self.watch_wake;
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if *guard != seen {
            return *guard;
        }
        let guard = match timeout {
            Some(wait) => {
                changed
                    .wait_timeout_while(guard, wait, |current| *current == seen)
                    .unwrap_or_else(|p| p.into_inner())
                    .0
            }
            None => changed
                .wait_while(guard, |current| *current == seen)
                .unwrap_or_else(|p| p.into_inner()),
        };
        *guard
    }

    /// Returns whether the operation has exhausted its total execution time.
    pub(crate) fn deadline_expired(&self) -> bool {
        self.deadline.expired()
    }

    /// Whether the press must end now: cancelled, or out of time.
    pub(crate) fn should_stop(&self) -> bool {
        self.is_cancelled() || self.deadline_expired()
    }

    /// How long the press has left. `None` when nothing limits it.
    pub(crate) fn remaining(&self) -> Option<Duration> {
        self.deadline.remaining()
    }

    /// Returns the configured total execution timeout for error reporting.
    pub(crate) fn overall_timeout(&self) -> Duration {
        self.deadline.timeout()
    }

    /// Starts the single recording scope owned by this execution.
    ///
    /// Create this scope before any recording preparation that a manual stop
    /// should be allowed to interrupt. Dropping it makes later stop requests
    /// ineligible. The guard travels to the capture thread, so it drops when
    /// capture ends rather than when the whole execution does.
    ///
    /// The scope announces both recording boundaries: `Recording` as it
    /// opens, and `Transcribing` as capture lets go of it, when it captured
    /// at all. That fixes their order by construction, whatever the capture
    /// backend does.
    pub(crate) fn start_recording(
        self: &Arc<Self>,
        delivery: DeliveryMode,
        route: TranscriptRoute,
        events: &DictationEventEmitter,
    ) -> Result<RecordingGuard, DictationError> {
        self.recording_state
            .compare_exchange(
                RecordingState::NotStarted as u8,
                RecordingState::Recording as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .map_err(|_state| DictationError::RecordingAlreadyStarted)?;

        let guard = RecordingGuard {
            control: Arc::clone(self),
            events: events.clone(),
        };
        // Before `Recording`, whose start cue must play into silence.
        #[cfg(target_os = "macos")]
        self.mute_other_apps();
        events.emit(DictationStage::Recording {
            id: self.id,
            origin: self.origin,
            delivery,
            route,
        });
        Ok(guard)
    }

    #[cfg(target_os = "macos")]
    fn mute_other_apps(&self) {
        if self.sound_muting == SoundMuting::Never {
            return;
        }
        let (acquire, call_app) = (self.acquire_mute, self.call_app.clone());
        OutputSlot::mute(
            &self.output,
            move || acquire(call_app.id().as_deref()),
            self.id,
        );
    }

    fn restore_output(&self) {
        #[cfg(target_os = "macos")]
        {
            // Keep admission blocked until the native restore finishes.
            OutputSlot::release(&self.output);
        }
    }

    pub fn request_recording_stop(&self) -> bool {
        let stopped = self
            .recording_state
            .compare_exchange(
                RecordingState::Recording as u8,
                RecordingState::StopRequested as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        if stopped {
            self.notify_watch();
        }
        stopped
    }

    fn recording_started(&self) -> bool {
        self.recording_state.load(Ordering::Acquire) != RecordingState::NotStarted as u8
    }

    /// Holds Return back until the returned value disarms or drops, so
    /// every way a dictation ends lets Return through again.
    pub(crate) fn arm_return(self: &Arc<Self>, process: u32, focus: TargetFocus) -> ArmedReturn {
        self.target_process.store(process, Ordering::Relaxed);
        let blocked = focus == TargetFocus::Blocked;
        let _ = self
            .return_state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                let next = ReturnWord(raw)
                    .cleared(ReturnState::Armed)
                    .with_focus_blocked(blocked)
                    .next_epoch();
                Some(next.0)
            });
        self.notify_watch();
        ArmedReturn {
            control: Arc::clone(self),
        }
    }

    pub(crate) fn is_return_armed(&self) -> bool {
        ReturnWord(self.return_state.load(Ordering::Acquire)).phase() == ReturnState::Armed
    }

    pub(crate) fn focus_epoch(&self) -> FocusEpoch {
        ReturnWord(self.return_state.load(Ordering::Acquire)).epoch()
    }

    pub(crate) fn update_focus(&self, expected: FocusEpoch, focus: TargetFocus) {
        let blocked = match focus {
            TargetFocus::Ready => false,
            TargetFocus::Blocked => true,
            TargetFocus::Unknown => return,
        };
        let _ = self
            .return_state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                let word = ReturnWord(raw);
                if word.phase() != ReturnState::Armed || word.epoch() != expected {
                    return None;
                }
                Some(word.with_focus_blocked(blocked).0)
            });
    }

    /// The process the text still goes to, where a Return would cut it
    /// short. `None` once typing ended, while the target is blocked, or when
    /// it types into no app. Kept after the Return is taken, so a second one
    /// there joins it.
    fn target_process(&self) -> Option<u32> {
        let word = ReturnWord(self.return_state.load(Ordering::Acquire));
        // Read after the state's Acquire, which the arming Release orders.
        word.exposes_target()
            .then(|| self.target_process.load(Ordering::Relaxed))
    }

    /// A Return owed after the text went unpressed. Final once delivery
    /// ends.
    pub(crate) fn return_dropped(&self) -> bool {
        ReturnWord(self.return_state.load(Ordering::Acquire)).phase() == ReturnState::Dropped
    }

    /// Only after typing ends. A drop while typing still holds Return would
    /// let the person's Return reach the app and cut the text short.
    pub(crate) fn drop_submitted_return(&self) {
        let before = self
            .return_state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                let word = ReturnWord(raw);
                (word.phase() == ReturnState::Unarmed).then(|| word.cleared(ReturnState::Dropped).0)
            })
            .unwrap_or_else(|raw| raw);
        let phase = ReturnWord(before).phase();
        // Dropped already when the person's taken Return went unpressed.
        debug_assert!(
            phase == ReturnState::Unarmed || phase == ReturnState::Dropped,
            "a Return was dropped while typing still held it"
        );
    }

    /// Takes a Return pressed where the text goes: it ends recording,
    /// whatever the stop mode, and waits to be pressed after the rest of
    /// the text. False once typing ended or while the target is blocked.
    pub(crate) fn take_return(&self) -> bool {
        // Taken before recording stops: typing that ends in between keeps
        // the recording and lets the key through.
        let taken =
            match self
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    let word = ReturnWord(raw);
                    word.is_taking().then(|| word.cleared(ReturnState::Taken).0)
                }) {
                Ok(_) => true,
                Err(raw) => ReturnWord(raw).phase() == ReturnState::Taken,
            };
        if taken {
            self.request_recording_stop();
            self.notify_watch();
        }
        taken
    }

    /// Announces the terminal stage. A later call announces nothing, so a
    /// crash after the stage adds no second one. Waits for capture first, so
    /// `Transcribing` never follows the stage and its cue is audible.
    pub(crate) fn announce_terminal_stage(
        &self,
        stage: DictationStage,
        events: &DictationEventEmitter,
    ) {
        debug_assert!(
            matches!(
                stage,
                DictationStage::Delivered { .. }
                    | DictationStage::Cancelled
                    | DictationStage::Failed(_)
            ),
            "`{}` does not end a dictation",
            stage.label()
        );
        self.await_capture_release();
        if !self.terminal_announced.swap(true, Ordering::AcqRel) {
            events.emit(stage);
        }
    }

    /// Asks capture to stop and waits for it to let go of its scope, up to
    /// `CAPTURE_RELEASE_TIMEOUT`.
    fn await_capture_release(&self) {
        self.request_recording_stop();
        if self.capture_abandoned.load(Ordering::Acquire) {
            return;
        }
        let waited = Instant::now();
        while self.recording_open() && waited.elapsed() < CAPTURE_RELEASE_TIMEOUT {
            thread::sleep(CAPTURE_RELEASE_POLL);
        }
        if self.recording_open() {
            self.capture_abandoned.store(true, Ordering::Release);
            tracing::warn!(
                recording = %self.id,
                "capture did not let go of the recording in time"
            );
            // The terminal stage's cue has to be audible.
            self.restore_output();
        }
    }

    fn recording_open(&self) -> bool {
        let state = self.recording_state.load(Ordering::Acquire);
        state == RecordingState::Recording as u8 || state == RecordingState::StopRequested as u8
    }
}

/// The dictation holding the microphone, as a key sees it. Its commands
/// act on this dictation only, so a decision made on a stale look fails
/// instead of landing on the next one.
#[derive(Clone)]
pub struct ActiveDictation {
    control: Arc<ExecutionControl>,
}

impl ActiveDictation {
    pub(crate) fn new(control: Arc<ExecutionControl>) -> Self {
        Self { control }
    }

    /// Still capturing, with no stop asked for yet.
    pub fn is_recording(&self) -> bool {
        self.control.recording_state.load(Ordering::Acquire) == RecordingState::Recording as u8
    }

    /// Cancelled, or out of time: it ends without its Return or a stop.
    pub fn is_ending(&self) -> bool {
        self.control.should_stop()
    }

    /// The process its text still goes to, where a Return would cut it
    /// short.
    pub fn target_process(&self) -> Option<u32> {
        self.control.target_process()
    }

    /// Ends recording; the dictation goes on to transcribe. False when it
    /// was not recording.
    pub fn stop_recording(&self) -> bool {
        self.control.request_recording_stop()
    }

    /// Takes a Return pressed where the text goes, to press after it. Ends
    /// recording. False once typing ended or while the target is blocked: the
    /// key belongs to the app.
    pub fn take_return(&self) -> bool {
        self.control.take_return()
    }

    /// Takes the person's Escape: the dictation types nothing more and saves
    /// nothing. False when the key belongs to the app. A client owns Escape,
    /// as the terminal does, or the dictation was ending or had its result.
    pub fn take_escape(&self) -> bool {
        if self.control.escape != EscapeRule::Cancels {
            return false;
        }
        if let Some(undo) = self.control.undo.get() {
            return undo.cancel(&self.control);
        }
        self.control.cancel()
    }
}

/// A dictation holding Return back while its text is still coming.
#[derive(Debug)]
pub(crate) struct ArmedReturn {
    control: Arc<ExecutionControl>,
}

impl ArmedReturn {
    pub(crate) fn hold_for_person(&self) {
        let _ =
            self.control
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    let word = ReturnWord(raw);
                    (word.phase() == ReturnState::Armed).then(|| word.hold_for_person().0)
                });
    }

    /// Aria won't press the Return the person pressed. It can have been meant for
    /// a suggestion that later text closed, and would send the draft instead. It
    /// stays taken until typing ends, or a second Return would reach the app and
    /// cut the text short.
    pub(crate) fn give_up_taken(&self) {
        let _ =
            self.control
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    (ReturnWord(raw).phase() == ReturnState::Taken).then_some(raw | RETURN_GIVEN_UP)
                });
    }

    /// After a post, with where it found focus. `Unknown` keeps the earlier
    /// answer until a new look.
    pub(crate) fn resume(&self, focus: TargetFocus) {
        let _ =
            self.control
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    let word = ReturnWord(raw);
                    (word.phase() == ReturnState::Armed).then(|| {
                        word.cleared(ReturnState::Armed)
                            .with_focus_blocked(match focus {
                                TargetFocus::Ready => false,
                                TargetFocus::Blocked => true,
                                TargetFocus::Unknown => word.is_focus_blocked(),
                            })
                            .next_epoch()
                            .0
                    })
                });
    }

    /// Lets Return through again. A Return the person pressed meanwhile
    /// counts as dropped until its token says it was pressed.
    pub(crate) fn finish(self) -> Option<TakenReturn> {
        let word = self.release()?;
        Some(TakenReturn {
            control: Arc::clone(&self.control),
            is_given_up: word.0 & RETURN_GIVEN_UP != 0,
        })
    }

    /// The state of a Return the person pressed. `None` if there was none, or on
    /// a second call.
    fn release(&self) -> Option<ReturnWord> {
        let released =
            self.control
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    let word = ReturnWord(raw);
                    match word.phase() {
                        ReturnState::Armed => Some(word.cleared(ReturnState::Unarmed).0),
                        ReturnState::Taken => Some(word.cleared(ReturnState::Dropped).0),
                        _ => None,
                    }
                });
        if released.is_ok() {
            self.control.notify_watch();
        }
        released
            .ok()
            .map(ReturnWord)
            .filter(|word| word.phase() == ReturnState::Taken)
    }
}

impl Drop for ArmedReturn {
    fn drop(&mut self) {
        self.release();
    }
}

/// A Return the person pressed while the text was coming, not yet pressed
/// in the app. Gone unpressed, it stays dropped.
#[derive(Debug)]
pub(crate) struct TakenReturn {
    control: Arc<ExecutionControl>,
    is_given_up: bool,
}

impl TakenReturn {
    pub(crate) fn is_given_up(&self) -> bool {
        self.is_given_up
    }

    pub(crate) fn mark_pressed(self) {
        let _ =
            self.control
                .return_state
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |raw| {
                    Some(ReturnWord(raw).cleared(ReturnState::Pressed).0)
                });
    }
}

/// RAII ownership of the stage during which manual recording stop is valid.
pub(crate) struct RecordingGuard {
    control: Arc<ExecutionControl>,
    events: DictationEventEmitter,
}

impl RecordingGuard {
    pub(crate) fn should_stop(&self) -> bool {
        self.control.capture_polled.store(true, Ordering::Release);
        self.control.should_stop()
            || self.control.recording_state.load(Ordering::Acquire)
                == RecordingState::StopRequested as u8
    }

    /// Whether the end of this scope is the end of a capture somebody is
    /// still waiting on. A scope that never captured, a cancelled run, or
    /// one whose terminal stage already went out says nothing: "working"
    /// would be a lie.
    fn ends_a_capture(&self) -> bool {
        let control = &self.control;
        control.capture_polled.load(Ordering::Acquire)
            && !control.is_cancelled()
            && !control.capture_abandoned.load(Ordering::Acquire)
    }
}

impl Drop for RecordingGuard {
    /// Announced before the state lands, so whoever waits on the state sees
    /// `Transcribing` ahead of their own terminal stage.
    fn drop(&mut self) {
        self.control.restore_output();
        if self.ends_a_capture() {
            self.events.emit(DictationStage::Transcribing);
        }
        self.control
            .recording_state
            .store(RecordingState::Finished as u8, Ordering::Release);
        self.control.notify_watch();
    }
}

struct ExecutionGuard<'a>(&'a ExecutionControl);

impl Drop for ExecutionGuard<'_> {
    fn drop(&mut self) {
        self.0.await_capture_release();
        self.0.restore_output();
    }
}

type NamesApp = Box<dyn Fn() -> Option<String> + Send + Sync>;

/// Which app's call a session follows now, if one does. Empty until the daemon
/// has sessions, which it makes after its dictation.
#[derive(Clone, Default)]
struct CallApp(Arc<OnceLock<NamesApp>>);

impl CallApp {
    #[cfg(target_os = "macos")]
    fn id(&self) -> Option<String> {
        self.0.get().and_then(|name| name())
    }
}

impl fmt::Debug for CallApp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("CallApp").finish_non_exhaustive()
    }
}

/// Owns execution control for dictation operations. Admission is the
/// microphone's, which every recording operation shares.
pub struct DictationCoordinator<E> {
    undo: UndoTracker,
    policy: DictationPolicy,
    executor: E,
    microphone: Arc<Gate>,
    sound_muting: SoundMuting,
    call_app: CallApp,
    /// Counts from one. The wire refuses zero.
    next_recording: Mutex<u64>,
}

impl<E> DictationCoordinator<E>
where
    E: DictationExecutor,
{
    pub fn new(policy: DictationPolicy, executor: E, microphone: Arc<Gate>) -> Self {
        Self {
            undo: UndoTracker::default(),
            policy,
            executor,
            microphone,
            sound_muting: SoundMuting::Never,
            call_app: CallApp::default(),
            next_recording: Mutex::new(1),
        }
    }

    #[must_use]
    pub fn with_sound_muting(mut self, sound_muting: SoundMuting) -> Self {
        self.sound_muting = sound_muting;
        self
    }

    /// Keeps a call audible while other apps are muted. `app` gives the
    /// [`App::id`](aria_platform::app_audio::App::id) of the app it is in. Only
    /// the first `app` counts.
    pub fn spare_call(&self, app: impl Fn() -> Option<String> + Send + Sync + 'static) {
        let _ = self.call_app.0.set(Box::new(app));
    }

    pub fn active_undo(&self) -> Option<Arc<Undo>> {
        self.undo.current()
    }

    /// Drop the handle off the async runtime. It joins the cleanup thread.
    pub fn take_deselect(&self) -> Option<aria_platform::delivery::Deselect> {
        self.undo.take_deselect()
    }

    fn run(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        claim: &Arc<Claim>,
        events: &DictationEventEmitter,
    ) -> Result<Executed, DictationError> {
        self.undo.start(control, &settings, claim, &self.microphone);
        struct UndoCleanup<'a> {
            control: &'a ExecutionControl,
            discard: bool,
        }
        impl Drop for UndoCleanup<'_> {
            fn drop(&mut self) {
                if self.discard
                    && let Some(undo) = self.control.undo.get()
                {
                    undo.discard();
                }
            }
        }
        let mut cleanup = UndoCleanup {
            control,
            discard: true,
        };
        let result =
            control.catching_crash(|| self.executor.execute(settings, audio, control, events));
        // The executor announces how its press ended. One that failed past
        // that, as a crash in its own cleanup does, left a recording open.
        // `claim` is still held: the stage names no recording, so one sent
        // after the claim drops would end the next press.
        if let Err(error) = &result
            && control.recording_started()
        {
            control.announce_terminal_stage(DictationStage::ended_by(error.into()), events);
        }
        if matches!(&result, Err(DictationError::Cancelled))
            && let Some(undo) = control.undo.get()
        {
            cleanup.discard = false;
            undo.cancelled(control.recording_id(), events);
        }
        result
    }

    pub fn execute(
        &self,
        settings: DictationSettings,
        escape: EscapeRule,
        cancellation: CancelToken,
        events: &DictationEventEmitter,
    ) -> Result<DictationOutcome, DictationError> {
        match self.admit(&settings, escape, cancellation, events)? {
            Admission::Execute(control, claim) => {
                let claim = Arc::new(claim);
                // Capture and the level meter log from their own threads,
                // outside this span.
                let _span =
                    tracing::info_span!("dictation", recording = %control.recording_id()).entered();
                let _execution = ExecutionGuard(&control);
                let started = Instant::now();
                let result = self.run(settings, PressAudio::Captured, &control, &claim, events);
                log_execution_result(&result, started);
                result.map(|executed| DictationOutcome::Completed(executed.result))
            }
            Admission::StopAccepted => Ok(DictationOutcome::StopAccepted),
        }
    }

    /// Runs a press on the `feed` that `device` pushes in as it records,
    /// and on nothing else. A watch tap's samples go in, and `after_text`
    /// gets how the press ended. It starts only while nothing records, and
    /// Escape, a manual press, or the auto-stop setting ends it. The device
    /// has no voice detector, so the quiet is judged here. The device plays
    /// its own cue, so the Mac doesn't mute other apps.
    /// `after_text` runs while the press still holds the microphone, so
    /// nothing records under a Return it presses.
    pub fn execute_pushed<T>(
        &self,
        feed: PushedFeed,
        device: Option<RecordingDevice>,
        mut settings: DictationSettings,
        cancellation: CancelToken,
        events: &DictationEventEmitter,
        after_text: impl FnOnce(Executed) -> Result<T, DictationError>,
    ) -> Result<T, DictationError> {
        settings.stop_mode = StopMode::Manual;
        let control = Arc::new(ExecutionControl::new(
            take_recording_id(&mut self.counter()),
            RecordingOrigin::Remote(device),
            EscapeRule::Cancels,
            cancellation,
            self.policy.deadline(),
            SoundMuting::Never,
        ));
        self.undo.cut_short();
        let _claim = match self.microphone.admit_pushed(Arc::clone(&control)) {
            PushedAdmitted::Claimed(claim) => claim,
            PushedAdmitted::Cancelled => return Err(DictationError::Cancelled),
            PushedAdmitted::TimedOut => {
                return Err(DictationError::OverallTimeout(control.overall_timeout()));
            }
            PushedAdmitted::Busy => {
                tracing::info!(
                    status = "rejected",
                    reason = "busy",
                    "pushed dictation rejected"
                );
                return Err(DictationError::Busy);
            }
        };
        if let Err(error) = self.executor.accept_press() {
            tracing::info!(
                status = "rejected",
                reason = error.status(),
                "pushed dictation rejected"
            );
            return Err(error);
        }
        #[cfg(feature = "latency-bench")]
        aria_kit::marks::claimed();
        tracing::info!(
            status = "admitted",
            recording = %control.recording_id(),
            delivery_mode = ?settings.delivery_mode,
            output_mode = ?settings.output_mode,
            "pushed dictation admitted"
        );
        let claim = Arc::new(_claim);
        let _span = tracing::info_span!("dictation", recording = %control.recording_id()).entered();
        let _execution = ExecutionGuard(&control);
        let started = Instant::now();
        let result = self.run(settings, PressAudio::Pushed(feed), &control, &claim, events);
        log_execution_result(&result, started);
        after_text(result?)
    }

    /// Announces a refusal while the refused press still holds the
    /// microphone. Its `Failed` names no recording, so it must reach
    /// subscribers before the next press opens.
    fn admit(
        &self,
        settings: &DictationSettings,
        escape: EscapeRule,
        cancellation: CancelToken,
        events: &DictationEventEmitter,
    ) -> Result<Admission, DictationError> {
        #[cfg_attr(
            not(target_os = "macos"),
            allow(unused_mut, reason = "only macOS mutes")
        )]
        let mut control = ExecutionControl::new(
            take_recording_id(&mut self.counter()),
            RecordingOrigin::Local,
            escape,
            cancellation,
            self.policy.deadline(),
            if self.mutes(settings.mute_sound) {
                SoundMuting::Allowed
            } else {
                SoundMuting::Never
            },
        );
        #[cfg(target_os = "macos")]
        control.call_app.clone_from(&self.call_app);
        let control = Arc::new(control);
        self.undo.cut_short();
        match self
            .microphone
            .admit_dictation(settings.stop_mode, Arc::clone(&control))
        {
            // A tap that ends a running recording arrives as `StopAccepted`,
            // so an excluded app can still stop one started elsewhere.
            Admitted::Claimed(_claim) if settings.application_excluded() => {
                tracing::info!(
                    status = "rejected",
                    reason = "application_excluded",
                    "dictation request rejected"
                );
                events.emit(DictationStage::Failed(RpcErrorCode::ApplicationExcluded));
                Err(DictationError::ApplicationExcluded)
            }
            Admitted::Claimed(claim) => {
                if let Err(error) = self.executor.accept_press() {
                    tracing::info!(
                        status = "rejected",
                        reason = error.status(),
                        "dictation request rejected"
                    );
                    events.emit(DictationStage::Failed((&error).into()));
                    return Err(error);
                }
                #[cfg(feature = "latency-bench")]
                aria_kit::marks::claimed();
                tracing::info!(
                    status = "admitted",
                    recording = %control.recording_id(),
                    stop_mode = ?settings.stop_mode,
                    delivery_mode = ?settings.delivery_mode,
                    output_mode = ?settings.output_mode,
                    "dictation execution admitted"
                );
                Ok(Admission::Execute(control, claim))
            }
            Admitted::StopAccepted => {
                tracing::info!(
                    status = "stop_accepted",
                    "dictation recording stop request accepted"
                );
                Ok(Admission::StopAccepted)
            }
            Admitted::Cancelled => Err(DictationError::Cancelled),
            Admitted::TimedOut => Err(DictationError::OverallTimeout(control.overall_timeout())),
            Admitted::Busy => {
                tracing::info!(
                    status = "rejected",
                    reason = "busy",
                    "dictation request rejected"
                );
                Err(DictationError::Busy)
            }
        }
    }

    /// Whether a recording may silence other apps, given the person's
    /// `mute_sound` setting.
    fn mutes(&self, mute_sound: bool) -> bool {
        self.sound_muting == SoundMuting::Allowed && mute_sound
    }

    fn counter(&self) -> MutexGuard<'_, u64> {
        self.next_recording
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Hears audio the caller captured, through the engine already loaded.
    pub fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        project: Option<&aria_settings::Directory>,
        cleanup: &Cleanup,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        self.executor.transcribe(
            recording,
            language,
            own_voice_only,
            project,
            cleanup,
            cancel,
        )
    }

    /// Ends one recording, whatever stop mode started it. The execution
    /// goes on to transcribe and deliver what it heard, so this asks for the
    /// end of the utterance, not the end of the dictation. False when that
    /// recording is not the one running.
    pub fn stop_recording(&self, recording: RecordingId) -> bool {
        self.microphone.stop_recording(recording)
    }
}

fn take_recording_id(next: &mut u64) -> RecordingId {
    let id = RecordingId(*next);
    *next += 1;
    id
}

fn log_execution_result<T>(result: &Result<T, DictationError>, started: Instant) {
    let elapsed = started.elapsed();
    #[cfg(feature = "latency-bench")]
    aria_kit::marks::execution_timed(elapsed);
    let elapsed_ms = elapsed.as_millis();
    match result {
        Ok(_) => tracing::info!(
            status = "completed",
            elapsed_ms,
            "dictation execution finished"
        ),
        Err(DictationError::Cancelled) => {
            tracing::info!(
                status = "cancelled",
                elapsed_ms,
                "dictation execution finished"
            );
        }
        Err(error) => tracing::warn!(
            status = error.status(),
            elapsed_ms,
            error = %error_chain(error),
            "dictation execution finished"
        ),
    }
}

/// The claim rides along so the microphone is released when the execution
/// ends, however it ends.
enum Admission {
    Execute(Arc<ExecutionControl>, Claim),
    StopAccepted,
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, sync_channel};
    use std::thread;

    use crate::dictation::testing::{
        Edge, HEARD, RecordsUntilStopped, TYPED_PROCESS, recording_started,
    };
    use aria_platform::delivery::OutputMode;
    use aria_settings::DeliveryMode;

    use super::*;

    fn settings(stop_mode: StopMode) -> DictationSettings {
        DictationSettings {
            stop_mode,
            route: crate::dictation::TranscriptRoute::TranscriptOnly,
            ..crate::dictation::testing::settings(DeliveryMode::Complete, OutputMode::Copy)
        }
    }

    fn empty_feed() -> PushedFeed {
        PushedFeed::new(
            Vec::new(),
            std::sync::mpsc::channel().1,
            Duration::ZERO,
            |_end| {},
        )
    }

    fn coordinator() -> (
        Arc<DictationCoordinator<RecordsUntilStopped>>,
        Receiver<Edge>,
        DictationEventEmitter,
    ) {
        let (executor, edges) = RecordsUntilStopped::new();
        let policy = DictationPolicy::new(Duration::from_secs(5)).expect("a valid policy");
        let coordinator = Arc::new(DictationCoordinator::new(
            policy,
            executor,
            crate::microphone::Gate::new(),
        ));
        (coordinator, edges, DictationEventEmitter::unsubscribed())
    }

    #[test]
    fn a_recording_that_stops_on_silence_still_stops_on_request() {
        let (coordinator, recording, events) = coordinator();
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute(
                    settings(StopMode::OnSilence),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &events,
                )
            })
        };
        let id = recording_started(&recording);

        assert!(coordinator.stop_recording(id));

        let outcome = running.join().expect("the run ends").expect("it succeeds");
        assert_eq!(
            outcome,
            DictationOutcome::Completed(DictationResult {
                text: HEARD.to_owned(),
                own_voice: false,
            })
        );
    }

    #[test]
    fn transcription_errors_keep_their_meaning() {
        let heard_nothing = CaptureError::NoSpeech(Duration::from_secs(1));

        assert!(matches!(
            DictationError::from(TranscriptionError::NoSpeech),
            DictationError::NoSpeech
        ));
        assert!(matches!(
            DictationError::from(TranscriptionError::Cancelled),
            DictationError::Cancelled
        ));
        assert!(matches!(
            DictationError::from(TranscriptionError::Capture(heard_nothing)),
            DictationError::NoSpeech
        ));
        assert!(matches!(
            DictationError::from(TranscriptionError::NoNativeStream),
            DictationError::Transcription(TranscriptionError::NoNativeStream)
        ));
    }

    #[test]
    fn a_speaker_failure_reports_as_a_transcription_failure() {
        assert_eq!(
            RpcErrorCode::from(&DictationError::Speaker(
                crate::hearing::TrackingError::Failed
            )),
            RpcErrorCode::TranscriptionFailed
        );
    }

    #[test]
    fn only_a_dictation_started_to_allow_it_takes_escape() {
        for (escape, taken) in [(EscapeRule::Cancels, true), (EscapeRule::Passes, false)] {
            let (coordinator, _recording, _events) = coordinator();
            let _admitted = coordinator
                .admit(
                    &settings(StopMode::Manual),
                    escape,
                    CancelToken::never(),
                    &DictationEventEmitter::unsubscribed(),
                )
                .unwrap();

            let active = coordinator.microphone.active_dictation().unwrap();

            assert_eq!(active.take_escape(), taken);
        }
    }

    #[test]
    fn an_escape_cancels_the_dictation_once() {
        let (coordinator, _recording, _events) = coordinator();
        let admitted = coordinator
            .admit(
                &settings(StopMode::Manual),
                EscapeRule::Cancels,
                CancelToken::never(),
                &DictationEventEmitter::unsubscribed(),
            )
            .unwrap();
        let Admission::Execute(control, _claim) = admitted else {
            panic!("the microphone was free");
        };
        let active = coordinator.microphone.active_dictation().unwrap();

        assert!(active.take_escape());

        assert!(control.is_cancelled(), "its caller's token can never fire");
        assert!(active.is_ending());
        assert!(!active.take_escape(), "it was already ending");
    }

    #[test]
    fn an_escape_after_the_result_cancels_nothing() {
        let control = ExecutionControl::for_test_lasting(
            EscapeRule::Cancels,
            CancelToken::new(),
            Duration::from_secs(5),
        );
        let active = ActiveDictation::new(Arc::clone(&control));

        assert!(control.finish());

        assert!(!active.take_escape(), "the key belongs to the app");
        assert!(!control.is_cancelled());
    }

    #[test]
    fn a_cancelled_press_does_not_toggle_an_active_recording() {
        let (coordinator, recording, events) = coordinator();
        thread::scope(|scope| {
            let first = scope.spawn(|| {
                coordinator.execute(
                    settings(StopMode::Manual),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &events,
                )
            });
            let id = recording_started(&recording);
            let cancellation = CancelToken::new();
            cancellation.cancel();
            let next = coordinator.execute(
                settings(StopMode::Manual),
                EscapeRule::Passes,
                cancellation,
                &DictationEventEmitter::unsubscribed(),
            );
            let still_recording = coordinator.stop_recording(id);
            first.join().unwrap().unwrap();
            assert!(matches!(next, Err(DictationError::Cancelled)));
            assert!(still_recording);
        });
    }

    #[test]
    fn an_admission_deadline_during_cancelled_cleanup_reports_timeout() {
        let (mut coordinator, _recording, _events) = coordinator();
        let cancellation = CancelToken::new();
        let first = coordinator
            .admit(
                &settings(StopMode::Manual),
                EscapeRule::Passes,
                cancellation.clone(),
                &DictationEventEmitter::unsubscribed(),
            )
            .unwrap();
        cancellation.cancel();
        let timeout = Duration::from_millis(20);
        Arc::get_mut(&mut coordinator).unwrap().policy = DictationPolicy::new(timeout).unwrap();

        let started = Instant::now();
        let next = coordinator.admit(
            &settings(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &DictationEventEmitter::unsubscribed(),
        );

        assert!(matches!(next, Err(DictationError::OverallTimeout(actual)) if actual == timeout));
        assert!(started.elapsed() < Duration::from_millis(200));
        assert!(coordinator.microphone.admit_return_press().is_none());
        drop(first);
        assert!(coordinator.microphone.admit_return_press().is_some());
    }

    #[test]
    fn a_stop_naming_another_recording_is_refused() {
        let (coordinator, recording, events) = coordinator();
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute(
                    settings(StopMode::Manual),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &events,
                )
            })
        };
        let id = recording_started(&recording);

        assert!(!coordinator.stop_recording(RecordingId(id.0 + 1)));
        assert!(coordinator.stop_recording(id));
        running.join().expect("the run ends").expect("it succeeds");
    }

    fn excluded(stop_mode: StopMode) -> DictationSettings {
        DictationSettings {
            application: Some(aria_platform::delivery::Application {
                name: "1Password".into(),
                bundle_id: Some("com.1password.1password".into()),
            }),
            target: aria_platform::delivery::TargetPolicy {
                overridden_for: None,
                excluded: vec!["com.1password.1password".into()],
            },
            ..settings(stop_mode)
        }
    }

    #[test]
    fn an_app_with_aria_off_records_nothing_and_says_so() {
        let (coordinator, recording, _events) = coordinator();
        let (events, stages) = announcing();

        let refused = coordinator.execute(
            excluded(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &events,
        );

        assert!(matches!(refused, Err(DictationError::ApplicationExcluded)));
        assert_eq!(
            stages.recv().expect("the refusal is announced"),
            DictationStage::Failed(RpcErrorCode::ApplicationExcluded)
        );
        assert!(recording.try_recv().is_err(), "nothing was recorded");
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute(
                    settings(StopMode::Manual),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &DictationEventEmitter::unsubscribed(),
                )
            })
        };
        let id = recording_started(&recording);
        assert!(
            coordinator.stop_recording(id),
            "the microphone was released"
        );
        running.join().expect("the run ends").expect("it succeeds");
    }

    #[test]
    fn a_tap_in_an_app_with_aria_off_still_stops_a_running_recording() {
        let (coordinator, recording, events) = coordinator();
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute(
                    settings(StopMode::Manual),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &events,
                )
            })
        };
        recording_started(&recording);

        let stop = coordinator.execute(
            excluded(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &DictationEventEmitter::unsubscribed(),
        );

        assert!(matches!(stop, Ok(DictationOutcome::StopAccepted)));
        running.join().expect("the run ends").expect("it succeeds");
    }

    /// Records until stopped while its model is ready, and refuses once the
    /// test says the model's load failed.
    struct FailingModel {
        recorder: RecordsUntilStopped,
        failed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl DictationExecutor for FailingModel {
        fn execute(
            &self,
            settings: DictationSettings,
            audio: PressAudio,
            control: &Arc<ExecutionControl>,
            events: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            self.recorder.execute(settings, audio, control, events)
        }

        fn transcribe(
            &self,
            recording: &mut RecordingReader,
            language: &Language,
            own_voice_only: bool,
            project: Option<&aria_settings::Directory>,
            cleanup: &Cleanup,
            cancel: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            self.recorder.transcribe(
                recording,
                language,
                own_voice_only,
                project,
                cleanup,
                cancel,
            )
        }

        fn accept_press(&self) -> Result<(), DictationError> {
            if self.failed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(DictationError::SpeechModelUnavailable);
            }
            Ok(())
        }
    }

    fn failing_model() -> (
        Arc<DictationCoordinator<FailingModel>>,
        Receiver<Edge>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let (recorder, edges) = RecordsUntilStopped::new();
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let executor = FailingModel {
            recorder,
            failed: Arc::clone(&failed),
        };
        let policy = DictationPolicy::new(Duration::from_secs(5)).expect("a valid policy");
        let coordinator = Arc::new(DictationCoordinator::new(
            policy,
            executor,
            crate::microphone::Gate::new(),
        ));
        (coordinator, edges, failed)
    }

    #[test]
    fn a_failed_model_load_refuses_a_press_before_it_records() {
        let (coordinator, recording, failed) = failing_model();
        failed.store(true, std::sync::atomic::Ordering::SeqCst);
        let (events, stages) = announcing();

        let refused = coordinator.execute(
            settings(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &events,
        );

        assert!(matches!(
            refused,
            Err(DictationError::SpeechModelUnavailable)
        ));
        assert_eq!(
            stages.recv().expect("the refusal is announced"),
            DictationStage::Failed(RpcErrorCode::SpeechModelUnavailable)
        );
        assert!(stages.try_recv().is_err(), "nothing else was announced");
        assert!(recording.try_recv().is_err(), "nothing was recorded");
    }

    #[test]
    fn a_refusal_is_announced_before_the_refused_press_lets_go_of_the_microphone() {
        let (coordinator, _recording, failed) = failing_model();
        failed.store(true, std::sync::atomic::Ordering::SeqCst);
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let events = {
            let coordinator = Arc::clone(&coordinator);
            let held = Arc::clone(&held);
            DictationEventEmitter::forwarded_by(move |event| {
                if let super::super::DictationEvent::Stage(DictationStage::Failed(_)) = event {
                    let holds = coordinator.microphone.active_dictation().is_some();
                    held.lock().unwrap().push(holds);
                }
            })
        };

        for request in [settings(StopMode::Manual), excluded(StopMode::Manual)] {
            assert!(
                coordinator
                    .execute(request, EscapeRule::Passes, CancelToken::never(), &events)
                    .is_err()
            );
        }

        assert_eq!(
            *held.lock().unwrap(),
            [true, true],
            "no later press can open before the refusal"
        );
    }

    #[test]
    fn a_tap_after_a_failed_model_load_still_stops_a_running_recording() {
        let (coordinator, recording, failed) = failing_model();
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute(
                    settings(StopMode::Manual),
                    EscapeRule::Passes,
                    CancelToken::never(),
                    &DictationEventEmitter::unsubscribed(),
                )
            })
        };
        recording_started(&recording);
        failed.store(true, std::sync::atomic::Ordering::SeqCst);

        let stop = coordinator.execute(
            settings(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &DictationEventEmitter::unsubscribed(),
        );

        assert!(matches!(stop, Ok(DictationOutcome::StopAccepted)));
        running.join().expect("the run ends").expect("it succeeds");
    }

    /// An emitter whose every stage lands in the receiver, in order.
    fn announcing() -> (DictationEventEmitter, Receiver<DictationStage>) {
        let (heard, stages) = sync_channel(4);
        let events = DictationEventEmitter::subscribed_by("aria-test-stages", move |event| {
            if let super::super::DictationEvent::Stage(stage) = event {
                let _ = heard.send(stage);
            }
        });
        (events, stages)
    }

    /// The two boundaries a client acts on, in the order it needs them.
    #[test]
    fn the_recording_scope_announces_both_of_its_ends() {
        let (events, stages) = announcing();
        let control = ExecutionControl::for_test();

        let guard = control
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &events,
            )
            .expect("recording starts");
        assert_eq!(
            stages.recv().expect("recording is announced"),
            DictationStage::Recording {
                id: RecordingId(0),
                origin: crate::dictation::RecordingOrigin::Local,
                delivery: DeliveryMode::Complete,
                route: crate::dictation::TranscriptRoute::Deliver
            }
        );
        assert!(!guard.should_stop(), "capture polls, as a live one does");
        drop(guard);
        drop(events);
        assert_eq!(
            stages.recv().expect("the end is announced"),
            DictationStage::Transcribing
        );
    }

    #[test]
    fn a_cancelled_recording_does_not_pretend_to_recognize() {
        let (events, stages) = announcing();
        let cancel = CancelToken::new();
        let control = ExecutionControl::for_test_with_cancellation(cancel.clone());

        let guard = control
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &events,
            )
            .expect("recording starts");
        stages.recv().expect("recording is announced");
        cancel.cancel();
        assert!(guard.should_stop());
        drop(guard);
        drop(events);

        assert!(
            stages.recv().is_err(),
            "nothing follows a cancelled recording"
        );
    }

    /// A capture that failed to start never polled its stop. Its scope
    /// ends with no `Transcribing`: there was nothing to transcribe.
    #[test]
    fn a_capture_that_never_ran_does_not_pretend_to_recognize() {
        let (events, stages) = announcing();
        let control = ExecutionControl::for_test();

        let guard = control
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &events,
            )
            .expect("recording starts");
        stages.recv().expect("recording is announced");
        drop(guard);
        drop(events);

        assert!(
            stages.recv().is_err(),
            "nothing follows a capture that never ran"
        );
    }

    /// Records 1 when it mutes and 0 when it restores.
    #[cfg(target_os = "macos")]
    fn fake_output(writes: &Arc<std::sync::Mutex<Vec<u32>>>) -> OutputMute {
        writes.lock().unwrap().push(1);
        let writes = Arc::clone(writes);
        OutputMute::with_restore(move || writes.lock().unwrap().push(0))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_capture_that_never_lets_go_still_gets_its_sound_back() {
        let control = ExecutionControl::for_test();
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        OutputSlot::hold(&control.output, fake_output(&writes));
        let stuck = control
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            )
            .unwrap();

        control.await_capture_release();

        assert_eq!(*writes.lock().unwrap(), [1, 0]);
        drop(stuck);
        assert_eq!(*writes.lock().unwrap(), [1, 0]);
    }

    #[cfg(target_os = "macos")]
    fn muting_control(
        acquire_mute: fn(Option<&str>) -> Option<OutputMute>,
    ) -> Arc<ExecutionControl> {
        let mut control = ExecutionControl::new(
            RecordingId(0),
            RecordingOrigin::Local,
            EscapeRule::Passes,
            CancelToken::new(),
            Deadline::after(Duration::from_secs(5)),
            SoundMuting::Allowed,
        );
        control.acquire_mute = acquire_mute;
        Arc::new(control)
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn other_apps_go_quiet_before_the_start_cue() {
        static MUTED: AtomicBool = AtomicBool::new(false);
        fn mute(_: Option<&str>) -> Option<OutputMute> {
            MUTED.store(true, Ordering::SeqCst);
            Some(OutputMute::with_restore(|| {
                MUTED.store(false, Ordering::SeqCst);
            }))
        }
        let control = muting_control(mute);
        let (sender, quiet_at_start) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let crate::dictation::DictationEvent::Stage(DictationStage::Recording { .. }) = event
            {
                let _ = sender.send(MUTED.load(Ordering::SeqCst));
            }
        });

        let _guard = control
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &events,
            )
            .unwrap();

        assert!(quiet_at_start.recv().unwrap());
        control.restore_output();
        assert!(!MUTED.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_press_knows_the_call_that_a_session_follows_now() {
        let (executor, _edges) = RecordsUntilStopped::new();
        let coordinator = DictationCoordinator::new(
            DictationPolicy::new(Duration::from_secs(5)).unwrap(),
            executor,
            crate::microphone::Gate::new(),
        );
        coordinator.spare_call(|| Some("us.zoom.xos".to_owned()));

        let Ok(Admission::Execute(control, _claim)) = coordinator.admit(
            &settings(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::never(),
            &DictationEventEmitter::unsubscribed(),
        ) else {
            panic!("the microphone is free");
        };

        assert_eq!(control.call_app.id().as_deref(), Some("us.zoom.xos"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_slow_mute_never_holds_the_start_or_outlives_the_recording() {
        static MUTE_BLOCKED: std::sync::Mutex<()> = std::sync::Mutex::new(());
        static MUTED: AtomicBool = AtomicBool::new(false);
        static RESTORED: AtomicBool = AtomicBool::new(false);
        fn slow_mute(_: Option<&str>) -> Option<OutputMute> {
            drop(MUTE_BLOCKED.lock().unwrap());
            MUTED.store(true, Ordering::SeqCst);
            Some(OutputMute::with_restore(|| {
                RESTORED.store(true, Ordering::SeqCst);
            }))
        }
        let control = muting_control(slow_mute);
        let blocked = MUTE_BLOCKED.lock().unwrap();

        // On its own thread, so a start that waits for the mute fails the
        // test instead of hanging it.
        let starting = Arc::clone(&control);
        let (sender, start) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(starting.start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            ));
        });
        let _guard = start
            .recv_timeout(Duration::from_secs(5))
            .expect("the start waited for the mute")
            .unwrap();
        assert!(!MUTED.load(Ordering::SeqCst));
        control.restore_output();
        drop(blocked);

        let waited = Instant::now();
        while !RESTORED.load(Ordering::SeqCst) && waited.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(RESTORED.load(Ordering::SeqCst));
        assert!(!OutputSlot::is_muted(&control.output));
    }

    /// Tests resolve default settings, so only a coordinator allowed to mute
    /// may reach the real output.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_coordinator_allowed_to_mute_does_when_the_setting_is_on() {
        for (sound_muting, mute_sound, expected) in [
            (SoundMuting::Never, true, false),
            (SoundMuting::Allowed, false, false),
            (SoundMuting::Allowed, true, true),
        ] {
            let (executor, _edges) = RecordsUntilStopped::new();
            let coordinator = DictationCoordinator::new(
                DictationPolicy::new(Duration::from_secs(5)).unwrap(),
                executor,
                crate::microphone::Gate::new(),
            )
            .with_sound_muting(sound_muting);
            let mut request = settings(StopMode::Manual);
            request.mute_sound = mute_sound;

            let Ok(Admission::Execute(control, _claim)) = coordinator.admit(
                &request,
                EscapeRule::Passes,
                CancelToken::never(),
                &DictationEventEmitter::unsubscribed(),
            ) else {
                panic!("the microphone is free");
            };

            assert_eq!(control.sound_muting == SoundMuting::Allowed, expected);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn recording_cleanup_restores_without_a_terminal_event() {
        for ending in ["stop", "cancel", "deadline", "never_started", "panic"] {
            let events = DictationEventEmitter::unsubscribed();
            let timeout = if ending == "deadline" {
                Duration::ZERO
            } else {
                Duration::from_secs(5)
            };
            let cancellation = CancelToken::new();
            let control = Arc::new(ExecutionControl::new(
                RecordingId(0),
                RecordingOrigin::Local,
                EscapeRule::Passes,
                cancellation.clone(),
                Deadline::after(timeout),
                SoundMuting::Never,
            ));
            let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
            OutputSlot::hold(&control.output, fake_output(&writes));
            let guard = control
                .start_recording(
                    aria_settings::DeliveryMode::Complete,
                    crate::dictation::TranscriptRoute::Deliver,
                    &events,
                )
                .unwrap();
            match ending {
                "stop" => assert!(control.request_recording_stop()),
                "cancel" => cancellation.cancel(),
                "deadline" => assert!(guard.should_stop()),
                _ => {}
            }
            if ending == "panic" {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _recording = guard;
                    panic!("capture failed");
                }));
                assert!(result.is_err());
            } else {
                drop(guard);
            }
            assert_eq!(*writes.lock().unwrap(), [1, 0], "{ending}");
            drop(ExecutionGuard(&control));
            assert_eq!(*writes.lock().unwrap(), [1, 0], "{ending}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn executor_panic_restores_before_admission_and_late_capture_cleanup() {
        use std::sync::Mutex;

        struct PanickingExecutor {
            retained: Arc<Mutex<Option<RecordingGuard>>>,
            writes: Arc<Mutex<Vec<u32>>>,
        }

        impl DictationExecutor for PanickingExecutor {
            fn execute(
                &self,
                _: DictationSettings,
                _: PressAudio,
                control: &Arc<ExecutionControl>,
                events: &DictationEventEmitter,
            ) -> Result<Executed, DictationError> {
                OutputSlot::hold(&control.output, fake_output(&self.writes));
                let guard = control.start_recording(
                    aria_settings::DeliveryMode::Complete,
                    crate::dictation::TranscriptRoute::Deliver,
                    events,
                )?;
                assert!(!guard.should_stop());
                *self.retained.lock().unwrap() = Some(guard);
                panic!("executor failed while capture still owns its guard");
            }

            fn transcribe(
                &self,
                _: &mut RecordingReader,
                _: &Language,
                _: bool,
                _: Option<&aria_settings::Directory>,
                _: &Cleanup,
                _: &CancelToken,
            ) -> Result<Transcribed, DictationError> {
                panic!("this test executes local recording");
            }
        }

        let writes = Arc::new(Mutex::new(Vec::new()));
        let retained = Arc::new(Mutex::new(None));
        let microphone = Gate::new();
        let coordinator = DictationCoordinator::new(
            DictationPolicy::new(Duration::from_secs(5)).unwrap(),
            PanickingExecutor {
                retained: Arc::clone(&retained),
                writes: Arc::clone(&writes),
            },
            Arc::clone(&microphone),
        );
        let (events, stages) = announcing();
        let result = coordinator.execute(
            settings(StopMode::Manual),
            EscapeRule::Passes,
            CancelToken::new(),
            &events,
        );
        assert!(matches!(result, Err(DictationError::Crashed)));
        assert_eq!(*writes.lock().unwrap(), [1, 0]);

        let next = ExecutionControl::for_test();
        let Admitted::Claimed(_claim) =
            microphone.admit_dictation(StopMode::Manual, Arc::clone(&next))
        else {
            panic!("the failed execution must release admission");
        };
        OutputSlot::hold(&next.output, fake_output(&writes));
        let next_recording = next
            .start_recording(
                aria_settings::DeliveryMode::Complete,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            )
            .unwrap();
        drop(retained.lock().unwrap().take());
        assert_eq!(*writes.lock().unwrap(), [1, 0, 1]);
        drop(next_recording);
        assert_eq!(*writes.lock().unwrap(), [1, 0, 1, 0]);
        drop(events);
        assert_eq!(
            stages.iter().collect::<Vec<_>>(),
            [
                DictationStage::Recording {
                    id: RecordingId(1),
                    origin: crate::dictation::RecordingOrigin::Local,
                    delivery: DeliveryMode::Complete,
                    route: crate::dictation::TranscriptRoute::Deliver
                },
                DictationStage::Failed(RpcErrorCode::Internal),
            ]
        );
    }

    /// The stages a crashing press announces while it holds the microphone,
    /// and what its caller gets.
    fn crash_stages(
        on_recording: fn(ActiveDictation),
        press: impl FnOnce(
            &DictationCoordinator<crate::dictation::testing::CrashesAfterRecording>,
            &DictationEventEmitter,
        ) -> Result<(), DictationError>,
    ) -> (Vec<&'static str>, Result<(), DictationError>) {
        let microphone = Gate::new();
        let heard = Arc::new(Mutex::new(Vec::new()));
        let events = DictationEventEmitter::forwarded_by({
            let microphone = Arc::clone(&microphone);
            let heard = Arc::clone(&heard);
            move |event| {
                let super::super::DictationEvent::Stage(stage) = event else {
                    return;
                };
                let Some(active) = microphone.active_dictation() else {
                    return;
                };
                heard.lock().unwrap().push(stage.label());
                if matches!(stage, DictationStage::Recording { .. }) {
                    on_recording(active);
                }
            }
        });
        let coordinator = DictationCoordinator::new(
            DictationPolicy::new(Duration::from_secs(5)).unwrap(),
            crate::dictation::testing::CrashesAfterRecording,
            Arc::clone(&microphone),
        );

        let outcome = press(&coordinator, &events);

        let heard = heard.lock().unwrap().clone();
        (heard, outcome)
    }

    #[test]
    fn a_crash_announces_its_failure_before_the_microphone_frees() {
        let (local, local_outcome) = crash_stages(
            |_active| {},
            |coordinator, events| {
                coordinator
                    .execute(
                        settings(StopMode::Manual),
                        EscapeRule::Passes,
                        CancelToken::never(),
                        events,
                    )
                    .map(|_outcome| ())
            },
        );
        let (pushed, pushed_outcome) = crash_stages(
            |_active| {},
            |coordinator, events| {
                coordinator.execute_pushed(
                    empty_feed(),
                    Some(RecordingDevice::Phone),
                    settings(StopMode::Manual),
                    CancelToken::never(),
                    events,
                    |_executed| Ok(()),
                )
            },
        );

        assert_eq!(local, ["recording", "transcribing", "failed"]);
        assert_eq!(pushed, local);
        assert!(matches!(local_outcome, Err(DictationError::Crashed)));
        assert!(matches!(pushed_outcome, Err(DictationError::Crashed)));
    }

    #[test]
    fn a_crash_after_escape_still_ends_as_cancelled() {
        let (stages, outcome) = crash_stages(
            |active| assert!(active.take_escape()),
            |coordinator, events| {
                coordinator
                    .execute(
                        settings(StopMode::Manual),
                        EscapeRule::Cancels,
                        CancelToken::never(),
                        events,
                    )
                    .map(|_outcome| ())
            },
        );

        assert_eq!(stages, ["recording", "cancelled"]);
        assert!(matches!(outcome, Err(DictationError::Cancelled)));
    }

    #[test]
    fn a_second_terminal_stage_is_not_announced() {
        let (events, stages) = announcing();
        let control = ExecutionControl::for_test();
        let delivered = DictationStage::Delivered {
            outcome: None,
            words: 1,
        };

        control.announce_terminal_stage(delivered.clone(), &events);
        control.announce_terminal_stage(DictationStage::Failed(RpcErrorCode::Internal), &events);

        drop(events);
        assert_eq!(stages.iter().collect::<Vec<_>>(), [delivered]);
    }

    #[test]
    fn executor_panic_discards_tracked_undo() {
        struct PanickingExecutor {
            field: Mutex<Option<Arc<Mutex<String>>>>,
        }

        impl DictationExecutor for PanickingExecutor {
            fn execute(
                &self,
                _: DictationSettings,
                _: PressAudio,
                control: &Arc<ExecutionControl>,
                _: &DictationEventEmitter,
            ) -> Result<Executed, DictationError> {
                let undo = control.undo.get().expect("undo should be tracked");
                let field = self
                    .field
                    .lock()
                    .unwrap()
                    .take()
                    .expect("executor runs once");
                undo.insertion().record_test_insertion(field, "words");
                undo.inserted();
                panic!("executor failed mid-dictation");
            }

            fn transcribe(
                &self,
                _: &mut RecordingReader,
                _: &Language,
                _: bool,
                _: Option<&aria_settings::Directory>,
                _: &Cleanup,
                _: &CancelToken,
            ) -> Result<Transcribed, DictationError> {
                panic!("this test executes local recording");
            }
        }

        let field = Arc::new(Mutex::new(String::from("Draft: words")));
        let coordinator = DictationCoordinator::new(
            DictationPolicy::new(Duration::from_secs(5)).unwrap(),
            PanickingExecutor {
                field: Mutex::new(Some(Arc::clone(&field))),
            },
            Gate::new(),
        );
        let result = coordinator.execute(
            crate::dictation::testing::settings(DeliveryMode::Streaming, OutputMode::Insert),
            EscapeRule::Cancels,
            CancelToken::new(),
            &DictationEventEmitter::unsubscribed(),
        );
        assert!(matches!(result, Err(DictationError::Crashed)));
        assert!(coordinator.active_undo().is_none());
        assert_eq!(Arc::strong_count(&field), 1);
        assert_eq!(*field.lock().unwrap(), "Draft: words");
    }

    #[test]
    fn a_taken_return_dropped_before_its_press_stays_dropped() {
        let control = ExecutionControl::for_test();
        let armed = control.arm_return(1, TargetFocus::Ready);
        assert!(control.take_return());

        drop(armed);

        assert!(control.return_dropped());
        assert!(!control.take_return(), "typing ended");
    }

    #[test]
    fn a_refused_submission_drops_its_return_once_typing_ended() {
        let control = ExecutionControl::for_test();
        drop(control.arm_return(1, TargetFocus::Ready));

        control.drop_submitted_return();

        assert!(control.return_dropped());
    }

    // The invariant is a `debug_assert!`, so release builds never panic.
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a Return was dropped while typing still held it")]
    fn a_submitted_return_is_never_dropped_while_typing_holds_return() {
        let control = ExecutionControl::for_test();
        let _armed = control.arm_return(1, TargetFocus::Ready);

        control.drop_submitted_return();
    }

    fn streaming_recording() -> (Arc<ExecutionControl>, RecordingGuard) {
        let dictation = ExecutionControl::for_test();
        let recording = dictation
            .start_recording(
                DeliveryMode::Streaming,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            )
            .expect("recording starts");
        (dictation, recording)
    }

    #[test]
    fn a_dictation_types_into_its_app_until_typing_ends() {
        let (dictation, _recording) = streaming_recording();
        let active = ActiveDictation::new(Arc::clone(&dictation));
        assert_eq!(active.target_process(), None, "nothing is typing yet");

        let armed = dictation.arm_return(TYPED_PROCESS, TargetFocus::Ready);
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));
        assert!(active.take_return());
        assert!(!active.is_recording(), "the Return ended recording");
        assert_eq!(
            active.target_process(),
            Some(TYPED_PROCESS),
            "a second Return there joins the first"
        );

        assert!(
            armed.finish().is_some(),
            "the dictation learns of the Return"
        );
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return(), "the key belongs to the app again");
    }

    #[test]
    fn a_taken_return_ends_any_recording() {
        let (dictation, _recording) = streaming_recording();
        let _armed = dictation.arm_return(TYPED_PROCESS, TargetFocus::Ready);

        assert!(ActiveDictation::new(Arc::clone(&dictation)).take_return());
        assert!(
            !dictation.request_recording_stop(),
            "the Return already asked recording to stop"
        );
    }

    #[test]
    fn a_dropped_dictation_lets_return_through() {
        let dictation = ExecutionControl::for_test();
        drop(dictation.arm_return(TYPED_PROCESS, TargetFocus::Ready));

        let active = ActiveDictation::new(Arc::clone(&dictation));
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());
    }

    #[test]
    fn a_blocked_return_passes_until_every_blocker_clears() {
        let (dictation, _recording) = streaming_recording();
        let active = ActiveDictation::new(Arc::clone(&dictation));

        let armed = dictation.arm_return(TYPED_PROCESS, TargetFocus::Blocked);
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());
        assert!(active.is_recording(), "a passed Return never stops capture");

        let epoch = dictation.focus_epoch();
        dictation.update_focus(epoch, TargetFocus::Ready);
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));

        armed.hold_for_person();
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());

        dictation.update_focus(epoch, TargetFocus::Ready);
        assert_eq!(
            active.target_process(),
            None,
            "a focus update cannot clear a delivery hold"
        );

        let stale_epoch = dictation.focus_epoch();
        armed.resume(TargetFocus::Ready);
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));

        dictation.update_focus(stale_epoch, TargetFocus::Blocked);
        assert_eq!(
            active.target_process(),
            Some(TYPED_PROCESS),
            "a focus read from before a successful post is discarded"
        );

        let fresh_epoch = dictation.focus_epoch();
        dictation.update_focus(fresh_epoch, TargetFocus::Blocked);
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());

        armed.resume(TargetFocus::Blocked);
        assert!(
            !active.take_return(),
            "text typed past a suggestion leaves the Return to the app"
        );
        armed.resume(TargetFocus::Unknown);
        assert!(
            !active.take_return(),
            "a post that never looked clears nothing"
        );
        dictation.update_focus(dictation.focus_epoch(), TargetFocus::Ready);
        armed.resume(TargetFocus::Unknown);
        assert_eq!(active.target_process(), Some(TYPED_PROCESS));

        drop(armed);
        dictation.drop_submitted_return();
        assert!(dictation.return_dropped());
    }

    #[test]
    fn a_taken_return_stays_taken_when_the_target_blocks_afterward() {
        let dictation = ExecutionControl::for_test();
        let armed = dictation.arm_return(TYPED_PROCESS, TargetFocus::Ready);
        let active = ActiveDictation::new(Arc::clone(&dictation));
        let epoch = dictation.focus_epoch();

        assert!(active.take_return());
        armed.hold_for_person();
        dictation.update_focus(epoch, TargetFocus::Blocked);

        assert_eq!(active.target_process(), Some(TYPED_PROCESS));
        assert!(armed.finish().is_some());
    }

    #[test]
    fn a_pushed_press_keeps_the_microphone_until_after_its_text() {
        use crate::dictation::RecordingDevice;
        let (coordinator, edges, events) = coordinator();
        let running = {
            let coordinator = Arc::clone(&coordinator);
            thread::spawn(move || {
                coordinator.execute_pushed(
                    empty_feed(),
                    Some(RecordingDevice::Phone),
                    settings(StopMode::Manual),
                    CancelToken::never(),
                    &events,
                    |_executed| Ok(coordinator.microphone.admit_return_press().is_none()),
                )
            })
        };
        let Ok(Edge::Recording(id)) = edges.recv() else {
            panic!("the pushed press records");
        };
        assert!(coordinator.stop_recording(id));

        let held = running
            .join()
            .expect("the press thread")
            .expect("the press completes");

        assert!(held, "nothing takes the microphone before the text is done");
        assert!(coordinator.microphone.admit_return_press().is_some());
    }

    #[test]
    fn a_pushed_press_runs_with_the_stored_auto_stop() {
        use crate::dictation::RecordingDevice;
        use crate::dictation::testing::PressSpy;
        let spy = PressSpy::default();
        let policy = DictationPolicy::new(Duration::from_secs(5)).expect("a valid policy");
        let coordinator =
            DictationCoordinator::new(policy, spy.clone(), crate::microphone::Gate::new());
        let auto_stop = aria_kit::audio::AutoStop::default();

        let no_speech = coordinator.execute_pushed(
            empty_feed(),
            Some(RecordingDevice::Watch),
            DictationSettings {
                auto_stop: Some(auto_stop),
                ..settings(StopMode::Manual)
            },
            CancelToken::never(),
            &DictationEventEmitter::unsubscribed(),
            |_executed| Ok(()),
        );

        assert!(matches!(no_speech, Err(DictationError::NoSpeech)));
        assert_eq!(spy.runs(), [(Some(auto_stop), EscapeRule::Cancels)]);
    }
}
