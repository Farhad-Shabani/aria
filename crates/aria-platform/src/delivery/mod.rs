//! Delivery of completed text to user-facing platform destinations.

use std::path::Path;
use std::time::Duration;

#[cfg(target_os = "ios")]
mod ios;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod no_undo;

#[cfg(target_os = "ios")]
pub use ios::Destination;
#[cfg(target_os = "ios")]
pub use ios::IosTextDelivery as PlatformTextDelivery;
#[cfg(target_os = "linux")]
pub use linux::APP_ID;
#[cfg(target_os = "linux")]
pub use linux::Destination;
#[cfg(target_os = "linux")]
pub use linux::LinuxTextDelivery as PlatformTextDelivery;
#[cfg(target_os = "macos")]
pub use macos::Destination;
#[cfg(target_os = "macos")]
pub use macos::MacOsTextDelivery as PlatformTextDelivery;
#[cfg(target_os = "macos")]
pub use macos::{
    CompositionAction, CompositionEnd, CompositionOutcome, Deselect, DictationUndo, InputMethod,
    InputMethodAttachment, InputMethodCommand,
};
#[cfg(not(target_os = "macos"))]
pub use no_undo::{Deselect, DictationUndo};

#[cfg(not(any(target_os = "ios", target_os = "linux", target_os = "macos")))]
compile_error!("no text-delivery adapter exists for this target");

#[derive(Clone)]
pub struct DeliveryFactory {
    #[cfg(target_os = "linux")]
    session: linux::Session,
    #[cfg(target_os = "macos")]
    input_method: InputMethod,
}

impl DeliveryFactory {
    pub fn detect(_home: &Path) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            session: linux::Session::detect(_home),
            #[cfg(target_os = "macos")]
            input_method: InputMethod::default(),
        }
    }

    #[cfg(target_os = "macos")]
    pub fn input_method(&self) -> &InputMethod {
        &self.input_method
    }

    pub fn create(&self, timeout: Duration) -> Result<PlatformTextDelivery, DeliveryError> {
        #[cfg(target_os = "linux")]
        {
            self.session.create(timeout)
        }
        #[cfg(target_os = "macos")]
        {
            PlatformTextDelivery::new(timeout, self.input_method.clone())
        }
        #[cfg(target_os = "ios")]
        {
            PlatformTextDelivery::new(timeout)
        }
    }
}

pub use aria_kit::transcription::Caret;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Insert,
    InsertAndSubmit,
    // Copies only when insertion refuses before anything reaches the app.
    // Platforms without insertion copy outright.
    InsertOrCopy,
    Copy,
}

impl OutputMode {
    pub const ALL: &'static [Self] = &[
        Self::Insert,
        Self::InsertAndSubmit,
        Self::InsertOrCopy,
        Self::Copy,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Application {
    pub name: String,
    pub bundle_id: Option<String>,
}

/// What `finish` left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finished {
    /// The text, as typed.
    Typed,
    /// The text, then Return, as submission presses it.
    Submitted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnSupport {
    Unavailable,
    // A requested Return can check landing at press time. Swallowing a real
    // key cannot wait for that check.
    OfferOnly,
    // Someone tapping a phone can't see where Return goes.
    InterceptOnly,
    OfferAndIntercept,
}

impl ReturnSupport {
    pub fn offers(self) -> bool {
        matches!(self, Self::OfferOnly | Self::OfferAndIntercept)
    }

    pub fn intercepts(self) -> bool {
        matches!(self, Self::InterceptOnly | Self::OfferAndIntercept)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnIntent {
    Asked,
    /// The output mode presses it once the text lands.
    Automatic,
}

/// Where a delivery ended up. A request may allow either; a delivery did one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Inserted,
    Copied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoOutcome {
    Removed,
    /// Some or all of the text can be gone.
    Unconfirmed,
    /// Aria didn't delete any text.
    Refused,
}

/// What a destination does with text that arrives a few letters at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// A text field, where part of a word may open completions that a
    /// later key accepts.
    Field,
    /// A terminal where Aria can post part of a word.
    Shell,
}

pub trait TextDelivery: Send + Sync + 'static {
    type Prepared: Send;

    const DEFAULT_MODE: OutputMode;

    // False where the display server serves the clipboard from the process
    // that set it.
    const OUTLIVES_PROCESS: bool;

    // Whether segments may arrive one by one while recording. False where
    // delivery pastes: the next segment would replace the clipboard before
    // the app has read the last one.
    const STREAMS: bool = true;

    fn prepare(
        &self,
        mode: OutputMode,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Self::Prepared, DeliveryError>;

    fn track_undo(&self, _prepared: &mut Self::Prepared, _undo: &DictationUndo) {}

    fn finish(
        &self,
        prepared: &Self::Prepared,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Finished, DeliveryError>;

    /// Presses Return after the text. Refused once the caret leaves the text.
    /// An asked Return also goes out at the unmoved starting caret when the
    /// recording held no speech. `SubmissionUnverified` puts only the Return
    /// in doubt, not the text.
    fn press_return(
        &self,
        prepared: &Self::Prepared,
        intent: ReturnIntent,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError>;

    /// Under plain insertion, `TargetChanged` means nothing of `text` was
    /// typed, so the caller may offer the same text again.
    fn deliver(
        &self,
        prepared: &Self::Prepared,
        text: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError>;

    /// Start any caret watch before returning.
    /// The caret may move before the next segment.
    fn deliver_segment(
        &self,
        prepared: &Self::Prepared,
        text: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.deliver(prepared, text, should_cancel)
    }

    /// A timeout also returns `false`, even if the field hasn't caught up.
    fn insertion_pending(&self, _prepared: &Self::Prepared) -> bool {
        false
    }

    /// `None` means the caller must keep each streamed segment intact.
    fn paces(&self, _prepared: &Self::Prepared) -> Option<Input> {
        None
    }

    /// Checks whether `text` may be posted to `prepared` before pacing splits
    /// it across posts.
    fn validate(&self, _prepared: &Self::Prepared, _text: &str) -> Result<(), DeliveryError> {
        Ok(())
    }

    /// A closing space requires a bare caret immediately after the typed text.
    /// Extending active marked text skips that check. So does a terminal that
    /// never reports its cursor.
    fn deliver_closing_space(
        &self,
        prepared: &Self::Prepared,
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError>;

    /// The application keystrokes would reach now. `None` where the
    /// platform cannot tell.
    fn frontmost(&self) -> Option<Application>;

    /// The process `deliver` types into, so a key the person presses there
    /// can be told from one pressed in another app. `None` when it types
    /// into no app, or the platform cannot tell.
    fn target_process(&self, _prepared: &Self::Prepared) -> Option<u32> {
        None
    }

    fn target_application<'a>(&self, _prepared: &'a Self::Prepared) -> Option<&'a Application> {
        None
    }

    fn return_support(&self, _prepared: &Self::Prepared) -> ReturnSupport {
        ReturnSupport::Unavailable
    }

    /// Returns `Blocked` only when a check confirms the target refuses text in its app.
    /// Timeouts and other apps stay `Unknown`.
    fn initial_focus(&self, _prepared: &Self::Prepared) -> TargetFocus {
        TargetFocus::Ready
    }

    /// Where the look just before the last post found focus. `Blocked` if a
    /// Return would have chosen a suggestion, `Unknown` if there was no look.
    /// Outputs that can't see suggestions are always `Ready`.
    fn posted_focus(&self, _prepared: &Self::Prepared) -> TargetFocus {
        TargetFocus::Ready
    }

    /// The text beside the caret where `deliver` would type. Unknown unless
    /// the destination shows it.
    fn caret(&self, _prepared: &Self::Prepared) -> Caret {
        Caret::default()
    }

    /// The caret already captured by `prepare`, without reading the field again.
    fn prepared_caret(&self, _prepared: &Self::Prepared) -> Option<Caret> {
        None
    }

    /// After `CaretMoved`: moves typing to the caret the person put elsewhere
    /// in the same field, and returns the text beside it. `None` where typing
    /// goes on as before. Refuses with `TextSelected` while text is selected.
    fn follow_caret(&self, _prepared: &Self::Prepared) -> Result<Option<Caret>, DeliveryError> {
        Ok(None)
    }

    fn can_reuse_placement(&self, _prepared: &Self::Prepared) -> bool {
        false
    }

    /// Where `deliver` would type, on screen, or `None` without a visible
    /// caret.
    fn placement(&self, _prepared: &Self::Prepared) -> Option<Placement> {
        None
    }

    fn destination(&self, _prepared: &Self::Prepared) -> Option<Destination> {
        None
    }
}

/// The caret of the field being typed into, so text can be drawn beside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub caret: Rect,
    pub field: Option<Rect>,
    pub font: Option<Font>,
}

/// Screen points measured from the primary display's top-left corner.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetFocus {
    Ready,
    Blocked,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaretWatch {
    RecordingAndFocus,
    RecordingOnly,
    FocusOnly,
    Paused,
}

impl CaretWatch {
    pub fn shows_cursor(self) -> bool {
        matches!(self, Self::RecordingAndFocus | Self::RecordingOnly)
    }

    pub fn checks_focus(self) -> bool {
        matches!(self, Self::RecordingAndFocus | Self::FocusOnly)
    }
}

pub struct CaretSample {
    pub caret: CaretUpdate,
    pub focus: TargetFocus,
}

pub enum CaretUpdate {
    Overlay(Option<Rect>),
    Native,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Font {
    pub name: String,
    pub size: f64,
}

#[cfg(target_os = "macos")]
pub(crate) use macos::RETURN_VIRTUAL_KEY;
#[cfg(target_os = "macos")]
pub use macos::frontmost_application;

/// The process in front, when the platform can tell.
#[cfg(target_os = "macos")]
pub fn frontmost_process() -> Option<u32> {
    macos::frontmost_process().ok()
}

#[cfg(not(target_os = "macos"))]
pub fn frontmost_process() -> Option<u32> {
    None
}

#[cfg(not(target_os = "macos"))]
pub fn frontmost_application() -> Option<Application> {
    None
}

#[cfg(not(target_os = "macos"))]
impl Destination {
    pub fn recording_caret(
        &self,
    ) -> Option<fn(&aria_primitives::cancel::CancelToken, CaretWatch) -> Option<CaretSample>> {
        None
    }
}

/// Which apps text may reach: never one with Aria switched off, and only
/// the app whose overrides chose the settings, when one did.
///
/// Check it before `prepare`, which reads the focused field, and again
/// before each write. A pinned target must still be in front to receive
/// text, so a front app that passes here is the one written to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TargetPolicy {
    pub overridden_for: Option<String>,
    pub excluded: Vec<String>,
}

impl TargetPolicy {
    pub fn excludes(&self, application: Option<&Application>) -> bool {
        application
            .and_then(|application| application.bundle_id.as_deref())
            .is_some_and(|id| self.excluded.iter().any(|excluded| excluded == id))
    }

    /// Checks the application `delivery` would type into now.
    pub fn confirm_front(&self, delivery: &impl TextDelivery) -> Result<(), DeliveryError> {
        if self.overridden_for.is_none() && self.excluded.is_empty() {
            return Ok(());
        }
        self.confirm(delivery.frontmost().as_ref())
    }

    fn confirm(&self, front: Option<&Application>) -> Result<(), DeliveryError> {
        if self.excludes(front) {
            return Err(DeliveryError::ApplicationExcluded);
        }
        let Some(expected) = self.overridden_for.as_deref() else {
            return Ok(());
        };
        match front.and_then(|application| application.bundle_id.as_deref()) {
            Some(front) if front == expected => Ok(()),
            _ => Err(DeliveryError::TargetChanged),
        }
    }
}

/// The most text one delivery types.
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_DELIVERY_TIMEOUT: Duration = Duration::from_secs(30);

fn validate_text(text: &str) -> Result<(), DeliveryError> {
    if text.is_empty() {
        return Err(DeliveryError::EmptyText);
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(DeliveryError::TextTooLarge {
            actual_bytes: text.len(),
            maximum_bytes: MAX_TEXT_BYTES,
        });
    }
    // Typed text reaches the app in front as keystrokes, where an escape or
    // ^C acts on that app instead of landing as text.
    if text
        .chars()
        .any(|character| character.is_control() && !matches!(character, '\n' | '\t'))
    {
        return Err(DeliveryError::ControlCharacter);
    }
    Ok(())
}

/// Whether `text` contains a character that acts as Return when typed.
pub fn holds_line_break(text: &str) -> bool {
    text.contains(['\n', '\r', '\u{2028}', '\u{2029}'])
}

fn validate_timeout(timeout: Duration) -> Result<(), DeliveryError> {
    if timeout.is_zero() || timeout > MAX_DELIVERY_TIMEOUT {
        return Err(DeliveryError::InvalidTimeout {
            actual: timeout,
            maximum: MAX_DELIVERY_TIMEOUT,
        });
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum DeliveryError {
    #[error("delivery text must not be empty")]
    EmptyText,

    #[error("delivery text contains {actual_bytes} bytes; maximum is {maximum_bytes} bytes")]
    TextTooLarge {
        actual_bytes: usize,
        maximum_bytes: usize,
    },

    #[error("delivery text contains a control character other than a line break or tab")]
    ControlCharacter,

    /// Raised before any of the text is typed.
    #[cfg(target_os = "macos")]
    #[error("the text has line breaks, which the terminal in front would run as commands")]
    LineBreakInTerminal,

    #[error("delivery timeout must be greater than zero and at most {maximum:?}; got {actual:?}")]
    InvalidTimeout { actual: Duration, maximum: Duration },

    #[error("the clipboard rejected the transcript")]
    ClipboardRejected,

    #[error("text delivery could not identify an available destination")]
    TargetUnavailable,

    /// Under plain insertion, raised before any of the text being delivered
    /// is typed.
    #[error("the application or field selected for insertion lost focus")]
    TargetChanged,

    /// Raised before any of the text is typed. `follow_caret` can move
    /// typing to where the caret is now.
    #[error("the caret moved away from the text typed so far")]
    CaretMoved,

    /// Raised before any of the text is typed: typing would replace the
    /// selection.
    #[error("text is selected in the field")]
    TextSelected,

    /// Unlike `CaretMoved`, this must not retry at the current position.
    #[error("Aria could not verify where to type")]
    TargetUnverified,

    #[error("Aria is switched off in the app in front")]
    ApplicationExcluded,

    #[error("insertion is not available on {}", std::env::consts::OS)]
    InsertionUnsupported,

    #[cfg(target_os = "linux")]
    #[error(
        "pressing Return after a paste is not available on linux: nothing confirms the paste landed"
    )]
    SubmissionUnsupported,

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[error("could not confirm the paste; the text may or may not have reached the app")]
    PasteUnconfirmed,

    #[error("text delivery was cancelled")]
    Cancelled,

    #[error("text delivery exceeded its timeout of {0:?}")]
    Timeout(Duration),

    #[cfg(target_os = "macos")]
    #[error("insert and press Return presses its own Return, once")]
    SubmissionSpent,

    #[error(
        "Aria couldn’t confirm this field allows automatic submission, so it didn’t send Return"
    )]
    SubmissionUnverified,

    #[cfg(target_os = "macos")]
    #[error(
        "insertion needs permission: System Settings → Privacy & Security \
         → {} → turn on Aria",
        crate::accessibility::settings_pane()
    )]
    InsertionNotPermitted,

    #[cfg(target_os = "linux")]
    #[error(
        "insertion needs permission: allow Aria to control the keyboard when the \
         desktop asks; restart the service to be asked again"
    )]
    InsertionNotPermitted,

    /// Raised before any of the text is typed. Only macOS checks the focus.
    #[error("no text field has focus in the app in front")]
    NoTextField,

    /// Raised like `NoTextField`, when the app didn't say what has focus.
    #[error("the app in front didn't say what has focus")]
    FocusUnreadable,

    #[cfg(target_os = "macos")]
    #[error(
        "a process holds secure keyboard entry, which discards typed text — often a \
         password field or Terminal's Secure Keyboard Entry; turn it off or use copy mode"
    )]
    SecureInput,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn front(bundle_id: &str) -> Option<Application> {
        Some(Application {
            name: "App".into(),
            bundle_id: Some(bundle_id.into()),
        })
    }

    fn overridden_for(id: &str) -> TargetPolicy {
        TargetPolicy {
            overridden_for: Some(id.into()),
            ..TargetPolicy::default()
        }
    }

    #[test]
    fn text_with_a_control_character_other_than_a_line_break_or_tab_is_refused() {
        assert!(validate_text("one\ttwo\nthree").is_ok());
        for typed in ["rm -rf ~\u{1b}", "stop\u{3}", "back\r", "next\u{85}line"] {
            assert!(
                matches!(validate_text(typed), Err(DeliveryError::ControlCharacter)),
                "{typed:?}"
            );
        }
    }

    #[test]
    fn a_timeout_is_valid_above_zero_up_to_the_maximum() {
        assert!(matches!(
            validate_timeout(Duration::ZERO),
            Err(DeliveryError::InvalidTimeout { .. })
        ));
        assert!(validate_timeout(MAX_DELIVERY_TIMEOUT).is_ok());
        assert!(matches!(
            validate_timeout(MAX_DELIVERY_TIMEOUT + Duration::from_nanos(1)),
            Err(DeliveryError::InvalidTimeout { .. })
        ));
    }

    #[test]
    fn only_settings_chosen_for_another_app_refuse_delivery() {
        let anywhere = TargetPolicy::default();
        assert!(anywhere.confirm(None).is_ok());
        assert!(anywhere.confirm(front("com.b").as_ref()).is_ok());
        assert!(
            overridden_for("com.a")
                .confirm(front("com.a").as_ref())
                .is_ok()
        );
        assert!(matches!(
            overridden_for("com.a").confirm(front("com.b").as_ref()),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            overridden_for("com.a").confirm(None),
            Err(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn an_app_with_aria_off_receives_nothing() {
        let policy = TargetPolicy {
            excluded: vec!["com.secret".into()],
            ..overridden_for("com.secret")
        };

        assert!(matches!(
            policy.confirm(front("com.secret").as_ref()),
            Err(DeliveryError::ApplicationExcluded)
        ));
        assert!(policy.excludes(front("com.secret").as_ref()));
        assert!(!policy.excludes(front("com.other").as_ref()));
        assert!(!policy.excludes(None));
    }
}
