//! macOS text delivery: insertion posts synthetic keyboard events at the
//! focused application, copy writes the transcript to the pasteboard.

use std::cell::{Cell, RefCell};
use std::ffi::c_ulong;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSPasteboard, NSRunningApplication};
use objc2_core_graphics::{CGEvent, CGEventFlags, CGEventTapLocation};
use objc2_foundation::NSString;

use super::{
    Application, Caret, CaretSample, CaretUpdate, CaretWatch, DeliveryError, DeliveryOutcome,
    Finished, Input, OutputMode, Placement, ReturnIntent, ReturnSupport, TargetFocus, TextDelivery,
    validate_text, validate_timeout,
};
use crate::accessibility::Trust;
use crate::accessibility::element::{self, PopupFocus};

mod anchor;
mod caret;
mod input_method;
mod paste;
mod placement;
mod terminal;
mod undo;
mod window;

use anchor::{Anchoring, FocusLoss, LastLook, Observation, Post, RecordingField, Spot};
use caret::ShownCaret;
pub use input_method::{
    CompositionAction, CompositionEnd, CompositionOutcome, InputMethod, InputMethodAttachment,
    InputMethodCommand,
};
use paste::{Front, Paste, Tab};
use terminal::web::WebCursor;
use undo::{Backspace, Composed, MarkedWords};
pub use undo::{Deselect, DictationUndo};

/// Typing waits on the text field read. An app's first answer took over
/// 400 ms.
const FIELD_BUDGET: Duration = Duration::from_secs(1);
const PLAIN_TEXT_TYPE: &str = "public.utf8-plain-text";
// The concealed type asks clipboard managers not to record the transcript in
// their history. It is a convention, not an OS guarantee.
const CONCEALED_TYPE: &str = "org.nspasteboard.ConcealedType";

/// UTF-16 units carried by one posted event. CoreGraphics documents no maximum;
/// this is a conservative slice rather than a measured limit, because long
/// unicode payloads are widely reported to arrive truncated.
const UNITS_PER_EVENT: usize = 20;

/// The virtual key the posted events name. The unicode payload carries the
/// text, but the keycode still has to be an assigned one: measured on macOS 26,
/// `0x7F` and other unassigned codes are dropped before the application sees
/// them. `0x00` is `kVK_ANSI_A`, so an application that ignores the payload and
/// translates the keycode itself types "a" — the price of arriving at all.
const CARRIER_VIRTUAL_KEY: u16 = 0x00;
/// kVK_Return, the main Return key. The hotkey tap watches for it too.
pub(crate) const RETURN_VIRTUAL_KEY: u16 = 0x24;
const DELETE_VIRTUAL_KEY: u16 = 0x33;

/// Their text editors hide text from Accessibility by default, so undo there
/// uses marked text. Mirrored by the Mac app's `InputMethodInstaller`.
const COMPOSED_EDITORS: [&str; 2] = ["com.microsoft.VSCode", "com.microsoft.VSCodeInsiders"];

/// Carbon's `noErr`.
const NO_ERR: i32 = 0;

pub struct MacOsTextDelivery {
    /// How long a paste waits for an answer. Typed keys don't use it. Their
    /// checks wait on the app within their own budgets instead.
    timeout: Duration,
    input_method: InputMethod,
}

pub struct MacOsDeliveryTarget(Option<PreparedInsertion>);

struct PreparedInsertion {
    destination: InsertionTarget,
    anchoring: RefCell<Anchoring>,
    initial_caret: Caret,
    initial_focus: TargetFocus,
    mode: InsertionMode,
}

enum InsertionMode {
    Insert,
    Submit(Cell<Submission>),
    OrCopy,
}

impl MacOsDeliveryTarget {
    fn destination(&self) -> Option<&InsertionTarget> {
        Some(&self.0.as_ref()?.destination)
    }

    fn prepare_with(
        mode: OutputMode,
        observe: impl Fn() -> Facts,
        choose: impl FnOnce(u32) -> InsertionTarget,
        read: impl FnOnce(&InsertionTarget) -> PinnedRead,
    ) -> Result<Self, DeliveryError> {
        let mode = match mode {
            OutputMode::Copy => return Ok(Self(None)),
            OutputMode::Insert => InsertionMode::Insert,
            OutputMode::InsertAndSubmit => InsertionMode::Submit(Cell::new(Submission::Owed)),
            OutputMode::InsertOrCopy => InsertionMode::OrCopy,
        };
        let process = match insertable(observe()) {
            Ok(process) => process,
            Err(error) if matches!(mode, InsertionMode::OrCopy) => {
                tracing::warn!(%error, "no insertion target; delivering to the clipboard");
                return Ok(Self(None));
            }
            Err(error) => return Err(error),
        };
        let destination = choose(process);
        let mut anchoring = Anchoring::Pending;
        // Only this read can authorize replacement. Spacing reads at release
        // must not turn a selection made during recording into a choice.
        let (initial_caret, initial_focus) =
            read_caret_with(&destination, &mut anchoring, observe, read);
        if let InsertionMode::Submit(submission) = &mode
            && !matches!(anchoring, Anchoring::Anchored(_))
        {
            submission.set(Submission::Unbound);
        }
        Ok(Self(Some(PreparedInsertion {
            destination,
            anchoring: RefCell::new(anchoring),
            initial_caret,
            initial_focus,
            mode,
        })))
    }
}

impl PreparedInsertion {
    fn reserve_return(&self, intent: ReturnIntent) -> Result<Post, DeliveryError> {
        if let Some(undo) = &self.destination.undo
            && !undo.reserve_return()
        {
            return Err(DeliveryError::SubmissionSpent);
        }
        Ok(if intent == ReturnIntent::Asked && self.can_replay() {
            Post::Replay
        } else {
            Post::Return
        })
    }

    fn can_replay(&self) -> bool {
        let destination = &self.destination;
        let anchoring = self.anchoring.borrow();
        // The terminal alone can't name the pane an unbound press started in.
        anchoring.can_replay()
            || (!anchoring.is_bound()
                && destination.pins_ghostty()
                && destination.route.pins_pane())
    }

    fn check_return(
        &self,
        intent: ReturnIntent,
        should_cancel: &impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.check_return_with(
            intent,
            || {
                self.anchoring
                    .borrow()
                    .check_submission(Instant::now() + FIELD_BUDGET)
            },
            |post| {
                guard(
                    &self.destination,
                    (&mut self.anchoring.borrow_mut(), post),
                    should_cancel,
                    observe,
                )
            },
        )
    }

    fn check_return_with(
        &self,
        intent: ReturnIntent,
        check_submission: impl FnOnce() -> Result<(), DeliveryError>,
        guard: impl FnOnce(Post) -> Result<(), DeliveryError>,
    ) -> Result<(), DeliveryError> {
        let post = self.reserve_return(intent)?;
        if intent == ReturnIntent::Asked {
            return guard(post);
        }
        // The terminal accepted the paste, so only the Return is in doubt.
        if self.anchoring.borrow().ignores_caret() && !self.destination.route.posts_text_as_keys() {
            return Err(DeliveryError::SubmissionUnverified);
        }
        // The guard must be the last check before the key.
        let Err(refusal) = check_submission() else {
            return guard(post);
        };
        // The guard still shows whether the text landed. `CaretMoved` would
        // trigger a retry, which could miss this refusal.
        Err(match guard(post) {
            Ok(()) => refusal,
            Err(DeliveryError::CaretMoved) => DeliveryError::TargetUnverified,
            Err(error) => error,
        })
    }
}

struct InsertionTarget {
    process: u32,
    application: Option<Application>,
    route: Route,
    undo: Option<DictationUndo>,
    captured: Instant,
    field: Arc<RecordingField>,
    /// Whether the focus check before this post found a suggestion highlighted.
    /// `None` for a post that needed no check.
    popup_open: Cell<Option<bool>>,
}

impl InsertionTarget {
    fn send(&self, text: &str, timeout: Duration) -> Result<(), Undelivered> {
        let result = if self.popup_open.get() == Some(true) {
            self.send_past_popup(text, timeout)
        } else {
            self.route.send(self.process, text, timeout)
        };
        if let Some(undo) = &self.undo {
            match &result {
                Ok(()) => undo.posted(text),
                Err(_) => undo.discard_for("post failed"),
            }
        }
        result
    }

    /// VS Code accepts a suggestion when an event's text ends in a mark such as
    /// a comma. So each mark goes out with the letters after it, and only the
    /// last marks go out alone.
    fn send_past_popup(&self, text: &str, timeout: Duration) -> Result<(), Undelivered> {
        for (index, part) in split_before_marks(text).into_iter().enumerate() {
            self.route
                .send(self.process, part, timeout)
                .map_err(|error| match error {
                    Undelivered::Refused(error) if index > 0 => Undelivered::Uncertain(error),
                    error => error,
                })?;
        }
        Ok(())
    }

    fn marked(&self) -> Option<&MarkedWords> {
        self.undo.as_ref().map(DictationUndo::marked)
    }

    fn settle_marked(&self) {
        if let Some(marked) = self.marked() {
            marked.settle();
        }
    }

    /// False when none of `text` reached the app, so keys may type it.
    fn compose(&self, text: &str) -> Result<bool, DeliveryError> {
        match self.undo.as_ref().map(|undo| undo.compose(text)) {
            Some(Composed::Shown) => Ok(true),
            Some(Composed::Not) | None => Ok(false),
            Some(Composed::Unconfirmed) => Err(DeliveryError::PasteUnconfirmed),
        }
    }

    fn record_insertion(
        &self,
        text: &str,
        result: Result<DeliveryOutcome, DeliveryError>,
        observation: Observation,
        anchoring: &mut Anchoring,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let outcome = result.map_err(|error| match error {
            DeliveryError::TargetChanged => focus_lost(anchoring, self.route.lets_text_wait()),
            error => error,
        })?;
        let observation = match self.route {
            Route::Field(_) | Route::Terminal(_) => observation,
            Route::Paste(_) | Route::Tmux(_) => Observation::OnNextPost,
        };
        anchoring.after_typing(text, observation);
        Ok(outcome)
    }

    fn choose(process: u32) -> Self {
        // Woken as the press starts, so its fields are readable by the time
        // text arrives.
        caret::wake(process);
        let application = application(process);
        let route = Route::choose(process, application.as_ref());
        Self {
            process,
            application,
            route,
            undo: None,
            captured: Instant::now(),
            field: Arc::default(),
            popup_open: Cell::new(None),
        }
    }

    fn surface(&self) -> Surface {
        let is_ghostty = || {
            self.application
                .as_ref()
                .and_then(|app| app.bundle_id.as_deref())
                .is_some_and(paste::is_ghostty)
        };
        match &self.route {
            Route::Field(_) => Surface::Field,
            _ if is_ghostty() => Surface::Ghostty,
            Route::Terminal(_) => Surface::Terminal,
            Route::Paste(_) | Route::Tmux(_) => Surface::Paste,
        }
    }

    fn pins_ghostty(&self) -> bool {
        matches!(self.route, Route::Paste(_) | Route::Tmux(_))
            && matches!(self.surface(), Surface::Ghostty)
    }

    fn check_focus(&self, press: (&Anchoring, Post)) -> Result<Option<LastLook>, DeliveryError> {
        let popup = press.1.popup_focus();
        self.check_focus_with(
            press,
            || self.route.check_pin(self.process),
            |process, deadline| caret::read_focus_on(self.surface(), process, popup, deadline),
            |focus| focus.check_focus(Instant::now() + FIELD_BUDGET).map(|_| ()),
        )
    }

    fn check_focus_with(
        &self,
        (anchoring, post): (&Anchoring, Post),
        check_pin: impl Fn() -> Result<(), DeliveryError>,
        mut read: impl FnMut(u32, Instant) -> Result<caret::Focus, caret::Refusal>,
        confirm: impl FnOnce(&caret::Focus) -> Result<(), caret::Refusal>,
    ) -> Result<Option<LastLook>, DeliveryError> {
        let process = self.process;
        // Discard can still be keeping marked text. Only skip undo when no
        // work can intervene between the field read and the last look.
        let undo = self
            .undo
            .as_ref()
            .filter(|undo| !undo.is_discarded() || undo.marked().may_wait());
        if let Some(undo) = undo {
            check_pin()?;
            match &self.route {
                Route::Field(_) => {}
                Route::Terminal(_) => undo.before_screen_post(process, || Backspace::Posted),
                Route::Tmux(pane) | Route::Paste(Paste::Tmux(pane)) => {
                    undo.before_tmux_post(process, pane);
                }
                Route::Paste(Paste::Ghostty(terminal)) => {
                    undo.before_screen_post(process, || Backspace::Ghostty(terminal.clone()));
                }
            }
        }
        let deadline = Instant::now() + FIELD_BUDGET;
        let focus = read(process, deadline)
            .and_then(|mut focus| {
                match (&self.route, undo) {
                    // xterm.js draws marked text without sending it to the shell.
                    (Route::Field(_), Some(undo)) if focus.shown == ShownCaret::Element => {
                        self.field.revoke_initial();
                        undo.marked().keep();
                        undo.before_cursor_post(process, &focus, deadline);
                        let now = read(process, deadline)?;
                        if !focus.element.equal(&now.element) || now.shown != focus.shown {
                            return Err(caret::Refusal::Changed(
                                "terminal input changed during the read",
                            ));
                        }
                    }
                    (Route::Field(_), Some(undo)) if !undo.marked().is_on() => {
                        // Undo can refuse after seeing a different caret but
                        // before the last look sees that change.
                        undo.before_post(process, &mut focus, deadline)
                            .inspect_err(|_| self.field.revoke_initial())?;
                    }
                    _ => {}
                }
                self.surface().check(focus)
            })
            .inspect_err(|refusal| {
                tracing::debug!(reason = refusal.reason(), "no text field has focus");
            });
        self.popup_open
            .set(Some(focus.as_ref().is_ok_and(|focus| focus.popup_open)));
        // Return follows focus, which can move while the pin check waits.
        let returning = focus
            .as_ref()
            .ok()
            .filter(|_| post.is_return() && !self.route.posts_text_as_keys())
            .cloned();
        let look = anchoring.look(focus, post, deadline);
        check_pin()?;
        let look = look?;
        if let Some(focus) = returning {
            confirm(&focus).map_err(|refusal| match refusal {
                caret::Refusal::Unreadable(_) => refusal.into_error(),
                caret::Refusal::NoText(reason) | caret::Refusal::Changed(reason) => {
                    anchor::target_changed(reason)
                }
            })?;
        }
        Ok(look)
    }
}

#[derive(Clone)]
pub struct Destination {
    process: u32,
    captured: Instant,
    focused: Option<Focused>,
    field: Arc<RecordingField>,
    surface: Surface,
}

impl Destination {
    pub fn recording_caret(
        &self,
    ) -> Option<impl FnMut(&CancelToken, CaretWatch) -> Option<CaretSample> + Send + use<>> {
        let process = self.process;
        let field = Arc::clone(&self.field);
        let surface = self.surface;
        let mut terminal = match &self.focused {
            Some(Focused::Paste(paste)) => {
                Some(paste.recording_cursor(process, Arc::clone(&field), surface))
            }
            _ => None,
        };
        let mut web = WebCursor::new(process);
        Some(move |cancel: &CancelToken, watch: CaretWatch| {
            autoreleasepool(|_| {
                let in_front = || insertable(observe()).ok() == Some(process);
                let Some(refresh) = &mut terminal else {
                    let show_overlay = watch.shows_cursor();
                    if !show_overlay {
                        web.restore();
                    }
                    if watch == CaretWatch::Paused {
                        return Some(CaretSample {
                            caret: CaretUpdate::Unavailable,
                            focus: TargetFocus::Unknown,
                        });
                    }
                    let look = field.look(process, surface, show_overlay, in_front);
                    let caret = if show_overlay {
                        match look.position {
                            Ok((Spot::Element, _)) => web.mark(cancel),
                            // Restoring after a failed read would make the cursor flicker.
                            Err(caret::Refusal::Unreadable(_)) => {}
                            Ok((Spot::Offset(_), _))
                            | Err(caret::Refusal::NoText(_) | caret::Refusal::Changed(_)) => {
                                web.restore();
                            }
                        }
                        let tip = look.position.ok().filter(|_| !web.is_red());
                        CaretUpdate::Overlay(tip.map(|(_, rect)| rect))
                    } else {
                        CaretUpdate::Unavailable
                    };
                    return Some(CaretSample {
                        caret,
                        focus: look.focus,
                    });
                };
                refresh(&in_front, cancel, watch)
            })
        })
    }

    pub fn captured_at(&self) -> Instant {
        self.captured
    }

    pub fn working_folder(&self, deadline: Instant, cancel: &CancelToken) -> Option<PathBuf> {
        in_time(deadline, cancel, || {
            autoreleasepool(|_| match &self.focused {
                Some(Focused::Tab(tty)) => tty.working_folder(),
                Some(Focused::Window(pinned)) => {
                    window::working_folder(self.process, *pinned, deadline, cancel)
                }
                None => Err("the press pinned no tab"),
                Some(Focused::Paste(paste)) => paste.working_folder(self.process, deadline, cancel),
            })
        })
    }
}

fn in_time(
    deadline: Instant,
    cancel: &CancelToken,
    lookup: impl FnOnce() -> Result<PathBuf, &'static str>,
) -> Option<PathBuf> {
    let wanted = || {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        time_left(deadline).map(drop)
    };
    wanted()
        .and_then(|()| lookup())
        .and_then(|folder| wanted().map(|()| folder))
        .inspect_err(|reason| tracing::debug!(reason, "no working folder"))
        .ok()
}

/// How text travels to its app, chosen as the press starts.
enum Route {
    Field(Option<Focused>),
    Terminal(Option<Focused>),
    /// A modal editor reads a paste as text in any mode, where keys would
    /// run as its commands.
    Paste(Paste),
    Tmux(paste::TmuxPane),
}

#[derive(Clone, Copy)]
enum Surface {
    Field,
    Terminal,
    Paste,
    Ghostty,
}

impl Surface {
    /// Ghostty reports offset 0 or a screen highlight, never its cursor.
    fn ignores_caret(self, role: &str) -> bool {
        matches!(self, Self::Ghostty) && role == "AXTextArea"
    }

    fn check(self, mut focus: caret::Focus) -> Result<caret::Focus, caret::Refusal> {
        match self {
            Self::Terminal | Self::Paste | Self::Ghostty if focus.shown == ShownCaret::Unknown => {
                return Err(caret::Refusal::Changed("terminal selection unreadable"));
            }
            // A scripted paste targets the pinned surface, not an editor
            // that happens to have focus inside the same window.
            Self::Paste if focus.needs_clear_selection() => focus.shown = ShownCaret::Blocked,
            _ => {}
        }
        Ok(focus)
    }
}

#[derive(Clone)]
enum Focused {
    Paste(Paste),
    Tab(terminal::Tty),
    /// The app's front window as the press started, by its WindowServer
    /// number. Its document is read as the folder is asked for, so no press
    /// waits on the app.
    Window(cidre::cg::WindowId),
}

impl Route {
    fn choose(process: u32, application: Option<&Application>) -> Self {
        let bundle_id = application.and_then(|app| app.bundle_id.as_deref());
        let tab = match bundle_id {
            Some(bundle_id) => match Front::of(process, bundle_id) {
                Front::Paste(Paste::Tmux(pane)) => {
                    return Self::Tmux(pane);
                }
                Front::Paste(paste) => return Self::Paste(paste),
                Front::Keys(tab) => tab,
            },
            None => Tab::Unnamed,
        };
        let focused = match tab {
            Tab::Shell(tty) => terminal::Tty::pin(tty)
                .inspect_err(|reason| tracing::debug!(reason, "no pinned tab"))
                .ok()
                .map(Focused::Tab),
            // tmux runs in the tab, so its window's document shows only
            // where tmux started.
            Tab::UnpinnedPane => None,
            Tab::Unnamed => window::front_window(process).map(Focused::Window),
        };
        if bundle_id.is_some_and(paste::is_terminal) {
            Self::Terminal(focused)
        } else {
            Self::Field(focused)
        }
    }

    /// Whether text may wait for a press that knows no field. Keys post
    /// only into a text field, and a tmux paste finds its pane again.
    fn lets_text_wait(&self) -> bool {
        self.posts_text_as_keys() || self.pins_pane()
    }

    fn posts_text_as_keys(&self) -> bool {
        matches!(self, Self::Field(_) | Self::Terminal(_))
    }

    fn pins_pane(&self) -> bool {
        match self {
            Self::Tmux(_) => true,
            Self::Paste(paste) => paste.pins_target(),
            Self::Field(_) | Self::Terminal(_) => false,
        }
    }

    fn paces(&self) -> Option<Input> {
        match self {
            Self::Terminal(_) => Some(Input::Shell),
            Self::Field(_) => Some(Input::Field),
            Self::Tmux(pane) => pane.is_ghostty().then_some(Input::Shell),
            Self::Paste(paste) => paste.paces_letters().then_some(Input::Shell),
        }
    }

    /// Whether the terminal a paste route pinned still has focus. The keys
    /// route pins nothing. Its text field is checked as it posts.
    fn check_pin(&self, process: u32) -> Result<(), DeliveryError> {
        match self {
            Self::Field(_) | Self::Terminal(_) => Ok(()),
            Self::Tmux(pane) => pane.check_pin(),
            Self::Paste(paste) => paste.check_pin(process),
        }
    }

    fn send(&self, process: u32, text: &str, timeout: Duration) -> Result<(), Undelivered> {
        match self {
            Self::Terminal(_) if super::holds_line_break(text) => {
                Err(Undelivered::Refused(DeliveryError::LineBreakInTerminal))
            }
            // Posted events can't be recalled, so a failure partway through
            // may have typed some of the text.
            Self::Field(_) | Self::Terminal(_) => post(text).map_err(Undelivered::Uncertain),
            Self::Tmux(pane) => pane.paste(text, timeout),
            Self::Paste(paste) => paste.send(process, text, timeout),
        }
    }
}

enum Undelivered {
    /// None of it reached the app, so it may still go elsewhere.
    Refused(DeliveryError),
    /// Some or all of it may have reached the app.
    Uncertain(DeliveryError),
}

impl Undelivered {
    fn into_error(self) -> DeliveryError {
        match self {
            Self::Refused(error) | Self::Uncertain(error) => error,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Submission {
    Owed,
    /// The field couldn't be read as the press started. The text still
    /// types, but no Return follows: nothing shows which field it would reach.
    Unbound,
    Spent,
}

impl MacOsTextDelivery {
    pub(super) fn new(timeout: Duration, input_method: InputMethod) -> Result<Self, DeliveryError> {
        validate_timeout(timeout)?;
        Ok(Self {
            timeout,
            input_method,
        })
    }

    /// Types `text`. A streamed segment that lands in a bound field by keys
    /// starts a watch for it, before the next segment can look.
    fn post_text(
        &self,
        prepared: &MacOsDeliveryTarget,
        text: &str,
        observation: Observation,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        validate_text(text)?;
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }

        autoreleasepool(|_| {
            let Some(target) = &prepared.0 else {
                return write_transcript(&NSPasteboard::generalPasteboard(), text)
                    .map(|()| DeliveryOutcome::Copied);
            };
            let destination = &target.destination;
            let mut anchoring = target.anchoring.borrow_mut();
            if let InsertionMode::Submit(submission) = &target.mode
                && submission.get() == Submission::Spent
            {
                return Err(DeliveryError::SubmissionSpent);
            }
            if matches!(target.mode, InsertionMode::OrCopy) {
                let outcome = insert_or_copy(
                    destination,
                    &mut anchoring,
                    text,
                    self.timeout,
                    &should_cancel,
                    observe,
                    &NSPasteboard::generalPasteboard(),
                )?;
                if outcome == DeliveryOutcome::Inserted {
                    anchoring.after_typing(text, Observation::OnNextPost);
                }
                return Ok(outcome);
            }
            let result = insert(
                destination,
                (&mut anchoring, Post::Segment),
                text,
                self.timeout,
                &should_cancel,
                observe,
            );
            destination.record_insertion(text, result, observation, &mut anchoring)
        })
    }
}

impl TextDelivery for MacOsTextDelivery {
    type Prepared = MacOsDeliveryTarget;

    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<super::Application> {
        frontmost_application()
    }

    fn prepare(
        &self,
        mode: OutputMode,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Self::Prepared, DeliveryError> {
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        let prepared = autoreleasepool(|_| {
            MacOsDeliveryTarget::prepare_with(mode, observe, InsertionTarget::choose, read_in_pin)
        })?;
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        Ok(prepared)
    }

    fn track_undo(&self, prepared: &mut Self::Prepared, undo: &DictationUndo) {
        let Some(target) = &mut prepared.0 else {
            return undo.discard_for("clipboard");
        };
        let destination = &mut target.destination;
        destination.undo = Some(undo.clone());
        let bundle_id = destination
            .application
            .as_ref()
            .and_then(|application| application.bundle_id.as_deref());
        if matches!(destination.route, Route::Field(_))
            && bundle_id.is_some_and(|id| COMPOSED_EDITORS.contains(&id))
            && let Some(composition) = self.input_method.compose_in(destination.process)
        {
            undo.compose_with(composition);
            undo.prepare_web_terminal(destination.process);
        } else {
            undo.prepare(destination.process);
        }
    }

    fn finish(
        &self,
        prepared: &Self::Prepared,
        should_cancel: impl Fn() -> bool,
    ) -> Result<Finished, DeliveryError> {
        let Some(target) = &prepared.0 else {
            return Ok(Finished::Typed);
        };
        let InsertionMode::Submit(submission) = &target.mode else {
            return Ok(Finished::Typed);
        };
        match submission.get() {
            Submission::Spent => Err(DeliveryError::SubmissionSpent),
            Submission::Unbound => {
                submission.set(Submission::Spent);
                Err(DeliveryError::SubmissionUnverified)
            }
            // A refusal posts nothing, so the Return stays owed.
            Submission::Owed => autoreleasepool(|_| {
                target.check_return(ReturnIntent::Automatic, &should_cancel)?;
                submission.set(Submission::Spent);
                post_key(RETURN_VIRTUAL_KEY).map(|()| Finished::Submitted)
            }),
        }
    }

    fn press_return(
        &self,
        prepared: &Self::Prepared,
        intent: ReturnIntent,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        let target = prepared
            .0
            .as_ref()
            .ok_or(DeliveryError::TargetUnavailable)?;
        autoreleasepool(|_| {
            if let InsertionMode::Submit(submission) = &target.mode
                && (submission.get() != Submission::Owed || !target.can_replay())
            {
                return Err(DeliveryError::SubmissionSpent);
            }
            target.check_return(intent, &should_cancel)?;
            if let InsertionMode::Submit(submission) = &target.mode {
                submission.set(Submission::Spent);
            }
            post_key(RETURN_VIRTUAL_KEY)
        })
    }

    fn deliver(
        &self,
        prepared: &Self::Prepared,
        text: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        self.post_text(prepared, text, Observation::OnNextPost, should_cancel)
    }

    fn deliver_segment(
        &self,
        prepared: &Self::Prepared,
        text: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let on_loss = match prepared.0.as_ref().map(|target| &target.mode) {
            Some(InsertionMode::Submit(_)) => FocusLoss::Stop,
            _ => FocusLoss::Recheck,
        };
        self.post_text(
            prepared,
            text,
            Observation::Background(on_loss),
            should_cancel,
        )
    }

    fn insertion_pending(&self, prepared: &Self::Prepared) -> bool {
        prepared
            .0
            .as_ref()
            .is_some_and(|target| target.anchoring.borrow_mut().insertion_pending())
    }

    fn paces(&self, prepared: &Self::Prepared) -> Option<Input> {
        let target = prepared.0.as_ref()?;
        match target.mode {
            InsertionMode::Insert | InsertionMode::Submit(_) => target.destination.route.paces(),
            InsertionMode::OrCopy => None,
        }
    }

    fn validate(&self, prepared: &Self::Prepared, text: &str) -> Result<(), DeliveryError> {
        validate_text(text)?;
        if let Some(destination) = prepared.destination()
            && matches!(destination.route, Route::Terminal(_))
            && super::holds_line_break(text)
        {
            return Err(DeliveryError::LineBreakInTerminal);
        }
        Ok(())
    }

    fn deliver_closing_space(
        &self,
        prepared: &Self::Prepared,
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        validate_text(space)?;
        if should_cancel() {
            return Err(DeliveryError::Cancelled);
        }
        let target = prepared
            .0
            .as_ref()
            .ok_or(DeliveryError::TargetUnavailable)?;
        match &target.mode {
            InsertionMode::Submit(submission) if submission.get() == Submission::Spent => {
                return Err(DeliveryError::SubmissionSpent);
            }
            InsertionMode::OrCopy => return Err(DeliveryError::TargetUnavailable),
            _ => {}
        }
        autoreleasepool(|_| {
            let mut anchoring = target.anchoring.borrow_mut();
            insert(
                &target.destination,
                (&mut anchoring, Post::ClosingSpace),
                space,
                self.timeout,
                &should_cancel,
                observe,
            )?;
            anchoring.after_closing_space(space);
            Ok(())
        })
    }

    fn target_process(&self, prepared: &Self::Prepared) -> Option<u32> {
        Some(prepared.destination()?.process)
    }

    fn target_application<'a>(&self, prepared: &'a Self::Prepared) -> Option<&'a Application> {
        prepared.destination()?.application.as_ref()
    }

    fn return_support(&self, prepared: &Self::Prepared) -> ReturnSupport {
        let Some(target) = &prepared.0 else {
            return ReturnSupport::Unavailable;
        };
        if matches!(&target.mode, InsertionMode::Submit(submission) if submission.get() != Submission::Owed)
        {
            return ReturnSupport::Unavailable;
        }
        let destination = &target.destination;
        let anchoring = target.anchoring.borrow();
        // A press can start unbound, as in tmux copy mode. Its Return must
        // still end the dictation.
        let support = if !anchoring.is_bound() && destination.pins_ghostty() {
            ReturnSupport::InterceptOnly
        } else {
            anchoring.return_support(!matches!(destination.route, Route::Field(_)))
        };
        match support {
            ReturnSupport::InterceptOnly if destination.route.pins_pane() => {
                ReturnSupport::OfferAndIntercept
            }
            support => support,
        }
    }

    fn initial_focus(&self, prepared: &Self::Prepared) -> TargetFocus {
        prepared
            .0
            .as_ref()
            .map_or(TargetFocus::Ready, |target| target.initial_focus)
    }

    fn posted_focus(&self, prepared: &Self::Prepared) -> TargetFocus {
        let popup_open = prepared
            .destination()
            .and_then(|target| target.popup_open.get());
        match popup_open {
            Some(true) => TargetFocus::Blocked,
            Some(false) => TargetFocus::Ready,
            None => TargetFocus::Unknown,
        }
    }

    fn destination(&self, prepared: &Self::Prepared) -> Option<Destination> {
        let target = prepared.destination()?;
        let focused = match &target.route {
            Route::Field(focused) | Route::Terminal(focused) => focused.clone(),
            Route::Paste(paste) => Some(Focused::Paste(paste.clone())),
            Route::Tmux(pane) => Some(Focused::Paste(Paste::Tmux(pane.clone()))),
        };
        Some(Destination {
            process: target.process,
            captured: target.captured,
            focused,
            field: Arc::clone(&target.field),
            surface: target.surface(),
        })
    }

    fn caret(&self, prepared: &Self::Prepared) -> Caret {
        let Some(target) = &prepared.0 else {
            return Caret::default();
        };
        autoreleasepool(|_| {
            read_caret_with(
                &target.destination,
                &mut target.anchoring.borrow_mut(),
                observe,
                read_in_pin,
            )
            .0
        })
    }

    fn prepared_caret(&self, prepared: &Self::Prepared) -> Option<Caret> {
        Some(prepared.0.as_ref()?.initial_caret)
    }

    fn follow_caret(&self, prepared: &Self::Prepared) -> Result<Option<Caret>, DeliveryError> {
        let Some(target) = &prepared.0 else {
            return Ok(None);
        };
        if matches!(target.mode, InsertionMode::OrCopy) {
            return Ok(None);
        }
        autoreleasepool(|_| follow_caret_with(target, observe, read_in_pin))
    }

    fn can_reuse_placement(&self, prepared: &Self::Prepared) -> bool {
        prepared
            .destination()
            .is_some_and(|destination| autoreleasepool(|_| judge(destination, observe()).is_ok()))
    }

    fn placement(&self, prepared: &Self::Prepared) -> Option<Placement> {
        let target = prepared.0.as_ref()?;
        if matches!(target.mode, InsertionMode::OrCopy) {
            return None;
        }
        let destination = &target.destination;
        autoreleasepool(|_| {
            judge(destination, observe()).ok()?;
            let deadline = Instant::now() + placement::READ_BUDGET;
            let (field, caret) = target.anchoring.borrow().resting_caret(
                destination.surface(),
                destination.process,
                deadline,
            )?;
            placement::read(&field, caret, deadline)
        })
    }
}

fn follow_caret_with(
    target: &PreparedInsertion,
    observe: impl Fn() -> Facts,
    read: impl FnOnce(&InsertionTarget) -> PinnedRead,
) -> Result<Option<Caret>, DeliveryError> {
    let destination = &target.destination;
    judge(destination, observe())?;
    let (caret, focus, pin) = read(destination);
    judge(destination, observe())?;
    pin?;
    let moved = target.anchoring.borrow_mut().follow_caret(focus)?;
    Ok(moved.then_some(caret))
}

fn initial_focus(
    route: &Route,
    app_in_front: bool,
    pin: &Result<(), DeliveryError>,
    focus: &Result<caret::Focus, caret::Refusal>,
) -> TargetFocus {
    if !app_in_front {
        return TargetFocus::Unknown;
    }
    match (pin, focus) {
        (Err(DeliveryError::TargetChanged), _)
        | (_, Err(caret::Refusal::NoText(_) | caret::Refusal::Changed(_))) => TargetFocus::Blocked,
        (Err(_), _) if matches!(route, Route::Tmux(pane) if pane.initially_blocked()) => {
            TargetFocus::Blocked
        }
        (_, Ok(focus)) if focus.shown == ShownCaret::Blocked || focus.popup_open => {
            TargetFocus::Blocked
        }
        (Ok(()), Ok(_)) => TargetFocus::Ready,
        _ => TargetFocus::Unknown,
    }
}

/// Reads the caret typing continues from, and binds the field to it. Only a
/// read with the target in front binds: from behind, it may see another
/// app's secure input, or a field the user hasn't come back to.
fn read_caret_with(
    destination: &InsertionTarget,
    anchoring: &mut Anchoring,
    observe: impl Fn() -> Facts,
    read: impl FnOnce(&InsertionTarget) -> PinnedRead,
) -> (Caret, TargetFocus) {
    let (caret, focus, pin) = read(destination);
    let app_in_front = insertable(observe()).ok() == Some(destination.process);
    let initial = initial_focus(&destination.route, app_in_front, &pin, &focus);
    if pin.is_ok() && app_in_front {
        anchoring.start(focus, &destination.field);
        (caret, initial)
    } else {
        anchoring.spend_first_read();
        (Caret::default(), initial)
    }
}

type PinnedRead = (
    Caret,
    Result<caret::Focus, caret::Refusal>,
    Result<(), DeliveryError>,
);

/// The caret, the focused field, and whether the route's focus check passed
/// before and after the read. Only a field in the route's terminal may be
/// anchored, since the app's other windows have their own fields.
fn read_in_pin(destination: &InsertionTarget) -> PinnedRead {
    read_in_pin_with(
        destination,
        || destination.route.check_pin(destination.process),
        |process, deadline| {
            caret::read_focus_on(destination.surface(), process, PopupFocus::Field, deadline)
        },
        caret::context,
    )
}

fn read_in_pin_with(
    destination: &InsertionTarget,
    check_pin: impl Fn() -> Result<(), DeliveryError>,
    read: impl FnOnce(u32, Instant) -> Result<caret::Focus, caret::Refusal>,
    context: impl FnOnce(&caret::Focus, Instant) -> Result<Caret, &'static str>,
) -> PinnedRead {
    if let Err(error) = check_pin() {
        return (
            Caret::default(),
            Err(caret::Refusal::Unreadable("focus left the pinned terminal")),
            Err(error),
        );
    }
    let deadline = Instant::now() + caret::READ_BUDGET;
    let focus =
        read(destination.process, deadline).and_then(|focus| destination.surface().check(focus));
    let caret = match &focus {
        Ok(focus) if focus.selection().is_some() => {
            context(focus, deadline).unwrap_or_else(|reason| {
                tracing::debug!(reason, "caret context unknown");
                Caret::default()
            })
        }
        _ => Caret::default(),
    };
    (caret, focus, check_pin())
}

fn time_left(deadline: Instant) -> Result<Duration, &'static str> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or("the deadline passed")
}

/// Text may wait only when the press knows where it goes: its starting field,
/// or a route that finds its place again.
fn focus_lost(anchoring: &Anchoring, route_lets_text_wait: bool) -> DeliveryError {
    if anchoring.is_unavailable() && !route_lets_text_wait {
        return DeliveryError::TargetUnverified;
    }
    DeliveryError::TargetChanged
}

/// What the insertion guards check, read together so a test can supply them.
/// A route's focus check reads its app live instead.
struct Facts {
    trust: Trust,
    secure_input: bool,
    frontmost: Result<u32, DeliveryError>,
}

fn observe() -> Facts {
    Facts {
        trust: Trust::reuse_or_check(),
        secure_input: secure_input_enabled(),
        frontmost: frontmost_process(),
    }
}

/// The process that may receive typed text right now.
///
/// Permission is judged first because its refusal is the only one that tells
/// the user how to fix it.
fn insertable(facts: Facts) -> Result<u32, DeliveryError> {
    if !facts.trust.is_trusted() {
        return Err(DeliveryError::InsertionNotPermitted);
    }
    if facts.secure_input {
        return Err(DeliveryError::SecureInput);
    }
    facts.frontmost
}

fn insert(
    destination: &InsertionTarget,
    (anchoring, post): (&mut Anchoring, Post),
    text: &str,
    timeout: Duration,
    should_cancel: &impl Fn() -> bool,
    observe: impl Fn() -> Facts,
) -> Result<DeliveryOutcome, DeliveryError> {
    destination.settle_marked();
    destination.popup_open.set(None);
    // The app moves marked text itself, so its caret needs no check. The input
    // method refuses once the marked text has ended or changed length.
    let shown = destination.marked().is_some_and(MarkedWords::has_words)
        && judge(destination, observe()).is_ok()
        && !should_cancel()
        && destination.compose(text)?;
    if shown || guard_and_compose(destination, (anchoring, post), text, should_cancel, observe)? {
        anchoring.after_composing(text);
    } else {
        destination
            .send(text, timeout)
            .map_err(Undelivered::into_error)?;
    }
    Ok(DeliveryOutcome::Inserted)
}

/// False means the guard just passed, so keys may type `text`.
/// `PasteUnconfirmed` means some of `text` may already be in the app.
fn guard_and_compose(
    destination: &InsertionTarget,
    (anchoring, post): (&mut Anchoring, Post),
    text: &str,
    should_cancel: &impl Fn() -> bool,
    observe: impl Fn() -> Facts,
) -> Result<bool, DeliveryError> {
    loop {
        let may_wait = destination.marked().is_some_and(MarkedWords::may_wait);
        guard(destination, (anchoring, post), should_cancel, &observe)?;
        // An app can take a line break as Return, which chooses the suggestion.
        if destination.popup_open.get() == Some(true) && super::holds_line_break(text) {
            return Err(anchor::target_changed("a suggestion is highlighted"));
        }
        if destination.compose(text)? {
            return Ok(true);
        }
        if !may_wait {
            return Ok(false);
        }
    }
}

fn guard(
    destination: &InsertionTarget,
    (anchoring, post): (&mut Anchoring, Post),
    should_cancel: &impl Fn() -> bool,
    observe: impl Fn() -> Facts,
) -> Result<(), DeliveryError> {
    guard_with(
        destination,
        (anchoring, post),
        should_cancel,
        observe,
        |press| destination.check_focus(press),
    )
    .inspect_err(|error| {
        if !matches!(error, DeliveryError::FocusUnreadable) {
            anchoring.spend_first_read();
        }
        if !matches!(error, DeliveryError::Cancelled)
            && let Some(undo) = &destination.undo
        {
            undo.discard_for(match error {
                DeliveryError::CaretMoved => "caret moved before post",
                DeliveryError::TextSelected => "text selected before post",
                DeliveryError::TargetChanged => "target changed before post",
                DeliveryError::TargetUnverified => "target unverified before post",
                DeliveryError::FocusUnreadable => "focus unreadable before post",
                _ => "insertion guard refused post",
            });
        }
    })
}

fn guard_with(
    destination: &InsertionTarget,
    (anchoring, post): (&mut Anchoring, Post),
    should_cancel: &impl Fn() -> bool,
    observe: impl Fn() -> Facts,
    check_focus: impl FnOnce((&Anchoring, Post)) -> Result<Option<LastLook>, DeliveryError>,
) -> Result<(), DeliveryError> {
    // Retrying CaretMoved in a terminal could submit a different command.
    let refusal = |error| match error {
        DeliveryError::CaretMoved
            if post != Post::Segment && !matches!(destination.route, Route::Field(_)) =>
        {
            DeliveryError::TargetUnverified
        }
        error => error,
    };
    judge(destination, observe())?;
    // An app away from the front may report another caret, as a terminal
    // that reports itself empty, and that is no moved caret. The check waits on the
    // app, so the app is judged again before its refusal counts.
    if let Err(error) = anchoring.check(post) {
        judge(destination, observe())?;
        return Err(refusal(error));
    }
    if should_cancel() {
        return Err(DeliveryError::Cancelled);
    }
    let focus = check_focus((anchoring, post));
    // A route's focus check can wait on its app, and the user may leave
    // meanwhile. A key posted after it goes wherever focus is then,
    // and a refusal names what changed first.
    judge(destination, observe())?;
    let look = focus.map_err(refusal)?;

    // Check before typing: cancelling midway would leave a partial transcript
    // in the document while reporting failure.
    if should_cancel() {
        return Err(DeliveryError::Cancelled);
    }
    // Bound only now, since a refused guard posts nothing to that field.
    if let Some(look) = look {
        anchoring.accept(look, &destination.field)?;
    }
    Ok(())
}

fn judge(destination: &InsertionTarget, facts: Facts) -> Result<(), DeliveryError> {
    // Judged again rather than trusted from `prepare`: a whole recording and
    // transcription sit in between, and the user is free to switch windows,
    // click into a password field, or withdraw the grant during it. App focus is
    // judged before secure input, which is system-wide: a password field in
    // another app means the user left, not that this field refuses.
    if !facts.trust.is_trusted() {
        return Err(DeliveryError::InsertionNotPermitted);
    }
    // A front process that can't be read, as during Mission Control, isn't
    // this one either.
    if facts.frontmost.ok() != Some(destination.process) {
        return Err(anchor::target_changed("another app is frontmost"));
    }
    if facts.secure_input {
        return Err(DeliveryError::SecureInput);
    }
    Ok(())
}

fn post(text: &str) -> Result<(), DeliveryError> {
    // Every event is routed by focus at the moment the window server handles
    // it, so a window switch during this loop spills the rest into the new one.
    for chunk in unicode_chunks(text) {
        post_chunk(&chunk)?;
    }
    Ok(())
}

// Only text that reached nobody may go to the clipboard: a refusal from the
// guard, or from the app.
fn insert_or_copy(
    destination: &InsertionTarget,
    anchoring: &mut Anchoring,
    text: &str,
    timeout: Duration,
    should_cancel: &impl Fn() -> bool,
    observe: impl Fn() -> Facts,
    pasteboard: &NSPasteboard,
) -> Result<DeliveryOutcome, DeliveryError> {
    destination.settle_marked();
    let refusal = match guard_and_compose(
        destination,
        (anchoring, Post::Segment),
        text,
        should_cancel,
        observe,
    ) {
        Ok(true) => {
            anchoring.after_composing(text);
            return Ok(DeliveryOutcome::Inserted);
        }
        Ok(false) => match destination.send(text, timeout) {
            Ok(()) => return Ok(DeliveryOutcome::Inserted),
            Err(Undelivered::Refused(refusal)) => refusal,
            Err(Undelivered::Uncertain(error)) => return Err(error),
        },
        Err(error @ (DeliveryError::Cancelled | DeliveryError::PasteUnconfirmed)) => {
            return Err(error);
        }
        Err(refusal) => refusal,
    };
    // A guard refusal skipped its cancel check, and an app refusal came after
    // the send, so check again before copying.
    if should_cancel() {
        return Err(DeliveryError::Cancelled);
    }
    if matches!(refusal, DeliveryError::LineBreakInTerminal) {
        return paste_through_clipboard(destination.process, text, pasteboard);
    }
    // The spaces chosen for the caret don't belong on the clipboard.
    match write_transcript(pasteboard, text.trim_matches(' ')) {
        Ok(()) => {
            tracing::warn!(%refusal, "insertion refused; the transcript is on the clipboard");
            Ok(DeliveryOutcome::Copied)
        }
        // What refused the insertion is the actionable cause, so the clipboard
        // rejection is logged rather than returned in its place.
        Err(rejected) => {
            tracing::warn!(%refusal, %rejected, "insertion refused and the clipboard rejected it");
            Err(refusal)
        }
    }
}

// The text stays on the clipboard because nothing signals when the terminal
// has read it.
fn paste_through_clipboard(
    process: u32,
    text: &str,
    pasteboard: &NSPasteboard,
) -> Result<DeliveryOutcome, DeliveryError> {
    write_transcript(pasteboard, text)?;
    match paste::press_paste(process, Instant::now() + FIELD_BUDGET) {
        Ok(()) => Ok(DeliveryOutcome::Inserted),
        Err(paste::Unpasted::Uncertain) => Err(DeliveryError::PasteUnconfirmed),
        Err(paste::Unpasted::Missed(reason)) => {
            tracing::warn!(
                reason,
                "the terminal's Paste was not pressed; the text is on the clipboard"
            );
            // The spaces chosen for the caret don't belong on the clipboard.
            write_transcript(pasteboard, text.trim_matches(' '))?;
            Ok(DeliveryOutcome::Copied)
        }
    }
}

/// Whether any process has secure keyboard entry on — a password field, or
/// Terminal's Secure Keyboard Entry. The window server then drops synthetic
/// keystrokes without a word, so this is the only way to learn it first.
#[allow(
    unsafe_code,
    reason = "a Carbon entry point with no binding in this tree; it takes no \
              arguments and reads one global flag"
)]
fn secure_input_enabled() -> bool {
    #[link(name = "Carbon", kind = "framework")]
    unsafe extern "C-unwind" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    // SAFETY: no arguments, no state.
    unsafe { IsSecureEventInputEnabled() != 0 }
}

/// The process that owns keyboard focus.
///
/// `GetFrontProcess` is Carbon, deprecated since 10.9, and still the one call
/// that answers live from here. Each replacement was measured and fails:
/// `NSWorkspace.frontmostApplication` refreshes only when the main run loop
/// turns, and no daemon path turns one, so it freezes at its first answer.
/// The Accessibility API reports `kAXErrorCannotComplete` until the process
/// has talked to the window server, which the daemon never does. The window
/// list names the front *window's* owner, which misses Spotlight and every
/// application showing no window.
pub(super) fn frontmost_process() -> Result<u32, DeliveryError> {
    front_process_id()
        .and_then(|process| u32::try_from(process).ok())
        .filter(|process| *process > 0)
        .ok_or(DeliveryError::TargetUnavailable)
}

pub fn frontmost_application() -> Option<super::Application> {
    application(frontmost_process().ok()?)
}

fn application(process: u32) -> Option<super::Application> {
    autoreleasepool(|_| {
        let pid = i32::try_from(process).ok()?;
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        let name = app.localizedName()?.to_string();
        let bundle_id = app.bundleIdentifier().map(|id| id.to_string());
        Some(super::Application { name, bundle_id })
    })
}

/// Carbon's handle on a process.
#[repr(C)]
struct ProcessSerialNumber {
    high: u32,
    low: u32,
}

#[allow(
    unsafe_code,
    reason = "two Carbon entry points with no binding in this tree; the \
              invariants live on the SAFETY comments"
)]
fn front_process_id() -> Option<i32> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C-unwind" {
        fn GetFrontProcess(serial: *mut ProcessSerialNumber) -> i16;
        fn GetProcessPID(serial: *const ProcessSerialNumber, process: *mut i32) -> i32;
    }

    let mut serial = ProcessSerialNumber { high: 0, low: 0 };
    // SAFETY: `serial` is a live struct with Carbon's layout.
    if i32::from(unsafe { GetFrontProcess(&mut serial) }) != NO_ERR {
        return None;
    }
    let mut process = 0;
    // SAFETY: `serial` was filled in by the call above, and `process` points
    // at a live `i32`.
    let status = unsafe { GetProcessPID(&serial, &mut process) };
    (status == NO_ERR).then_some(process)
}

fn split_before_marks(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut after_mark = true;
    for (index, character) in text.char_indices() {
        let is_mark = character.is_ascii_punctuation();
        if is_mark && !after_mark {
            parts.push(&text[start..index]);
            start = index;
        }
        after_mark = is_mark;
    }
    parts.push(&text[start..]);
    parts
}

/// Splits the text into slices of at most [`UNITS_PER_EVENT`] UTF-16 units,
/// never through a character.
fn unicode_chunks(text: &str) -> Vec<Vec<u16>> {
    let mut chunks = Vec::new();
    let mut current: Vec<u16> = Vec::new();
    let mut buffer = [0u16; 2];

    for character in text.chars() {
        let encoded = character.encode_utf16(&mut buffer);
        if current.len() + encoded.len() > UNITS_PER_EVENT {
            chunks.push(std::mem::take(&mut current));
        }
        current.extend_from_slice(encoded);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

/// Posts one slice as a press and a release, both carrying the text.
///
/// Sent to the session rather than to the process the caller checked:
/// `CGEventPostToPid` would bind delivery to that process, but measured on
/// macOS 26 its events never arrive. Passes the daemon's own hotkey tap, which
/// ignores key-downs that carry the daemon's process ID (`hotkey/macos.rs`).
#[allow(
    unsafe_code,
    reason = "attaching the unicode string is a raw-pointer C call; the \
              invariants live on the SAFETY comment below"
)]
fn post_chunk(units: &[u16]) -> Result<(), DeliveryError> {
    for key_down in [true, false] {
        let Some(event) = CGEvent::new_keyboard_event(None, CARRIER_VIRTUAL_KEY, key_down) else {
            tracing::warn!("CoreGraphics refused to create a keyboard event");
            return Err(DeliveryError::TargetUnavailable);
        };
        // A modifier still held from the hotkey would otherwise turn the
        // transcript into shortcuts.
        CGEvent::set_flags(Some(&event), CGEventFlags(0));
        // SAFETY: `units` outlives the call, and its length is the count of
        // UTF-16 units it holds. CoreGraphics copies the buffer into the event.
        unsafe {
            CGEvent::keyboard_set_unicode_string(
                Some(&event),
                units.len() as c_ulong,
                units.as_ptr(),
            );
        }
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&event));
    }
    Ok(())
}

fn post_key(key: u16) -> Result<(), DeliveryError> {
    let down =
        CGEvent::new_keyboard_event(None, key, true).ok_or(DeliveryError::TargetUnavailable)?;
    let up =
        CGEvent::new_keyboard_event(None, key, false).ok_or(DeliveryError::TargetUnavailable)?;
    for event in [down, up] {
        CGEvent::set_flags(Some(&event), CGEventFlags(0));
        CGEvent::post(CGEventTapLocation::SessionEventTap, Some(&event));
    }
    Ok(())
}

fn write_transcript(pasteboard: &NSPasteboard, text: &str) -> Result<(), DeliveryError> {
    pasteboard.clearContents();
    // Concealed marker first: the transcript must never sit on the
    // pasteboard without it.
    let concealed =
        pasteboard.setString_forType(&NSString::from_str(""), &NSString::from_str(CONCEALED_TYPE));
    let written = pasteboard.setString_forType(
        &NSString::from_str(text),
        &NSString::from_str(PLAIN_TEXT_TYPE),
    );
    if !(concealed && written) {
        return Err(DeliveryError::ClipboardRejected);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TRANSCRIPT: &str = "private transcript";
    const TEST_TIMEOUT: Duration = Duration::from_secs(2);
    const PREPARED_TARGET: u32 = 4321;

    pub(super) fn keys() -> InsertionTarget {
        InsertionTarget {
            process: PREPARED_TARGET,
            application: None,
            route: Route::Field(None),
            undo: None,
            captured: Instant::now(),
            field: Arc::default(),
            popup_open: Cell::new(None),
        }
    }

    fn prepared(
        mode: OutputMode,
        focus: caret::Focus,
        front_after_read: u32,
    ) -> MacOsDeliveryTarget {
        MacOsDeliveryTarget::prepare_with(
            mode,
            after_first_read(|| permitted(Ok(front_after_read))),
            |_| keys(),
            |_| (Caret::default(), Ok(focus), Ok(())),
        )
        .unwrap()
    }

    #[test]
    fn only_a_selection_present_at_prepare_can_be_replaced() {
        let selected = || caret::Focus {
            shown: ShownCaret::Selection(cidre::cf::Range { loc: 1, len: 3 }),
            ..text_field(1)
        };
        for mode in [
            OutputMode::Insert,
            OutputMode::InsertOrCopy,
            OutputMode::InsertAndSubmit,
        ] {
            for chosen in [false, true] {
                let first = if chosen { selected() } else { text_field(1) };
                let prepared = prepared(mode, first, PREPARED_TARGET);
                let insertion = prepared.0.as_ref().unwrap();
                let mut anchoring = insertion.anchoring.borrow_mut();
                anchoring.start(Ok(selected()), &insertion.destination.field);
                let result = insertion.destination.check_focus_with(
                    (&anchoring, Post::Segment),
                    || Ok(()),
                    |_, _| Ok(selected()),
                    |_| Ok(()),
                );
                if chosen {
                    assert!(result.is_ok(), "{mode:?}");
                } else {
                    assert!(
                        matches!(result, Err(DeliveryError::TextSelected)),
                        "{mode:?}"
                    );
                }
            }
        }
    }

    fn delivery() -> MacOsTextDelivery {
        MacOsTextDelivery::new(TEST_TIMEOUT, InputMethod::default()).unwrap()
    }

    #[test]
    fn a_taken_return_before_typing_requires_the_original_bare_caret() {
        let target = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        let insertion = target.0.as_ref().unwrap();
        let post = insertion.reserve_return(ReturnIntent::Asked).unwrap();
        let look = |shown| {
            insertion.destination.check_focus_with(
                (&insertion.anchoring.borrow(), post),
                || Ok(()),
                |_, _| {
                    Ok(caret::Focus {
                        shown,
                        ..text_field(1)
                    })
                },
                |_| Ok(()),
            )
        };
        assert!(look(text_field(1).shown).is_ok());
        assert!(look(ShownCaret::Selection(cidre::cf::Range { loc: 1, len: 0 })).is_err());
        assert!(look(ShownCaret::Selection(cidre::cf::Range { loc: 0, len: 2 })).is_err());
    }

    pub(super) fn composed(focus: caret::Focus, text: &str) -> PreparedInsertion {
        let (input_method, _asked) =
            input_method::testing::attached(|_| CompositionOutcome::Applied);
        let mut insertion = prepared(OutputMode::Insert, focus, PREPARED_TARGET)
            .0
            .unwrap();
        let undo = DictationUndo::default();
        undo.compose_with(input_method.compose_in(PREPARED_TARGET).unwrap());
        insertion.destination.undo = Some(undo);
        assert!(insertion.destination.compose(text).unwrap());
        insertion.anchoring.borrow_mut().after_composing(text);
        insertion
    }

    #[test]
    fn text_only_targets_keep_their_process_but_cannot_take_return() {
        let delivery = delivery();
        for shown in [ShownCaret::Element, ShownCaret::Unknown] {
            let target = prepared(
                OutputMode::Insert,
                caret::Focus {
                    shown,
                    ..text_field(1)
                },
                PREPARED_TARGET,
            );
            assert_eq!(delivery.target_process(&target), Some(PREPARED_TARGET));
            assert_eq!(delivery.initial_focus(&target), TargetFocus::Ready);
            assert_eq!(delivery.return_support(&target), ReturnSupport::Unavailable);
        }
        let mut terminal = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        terminal.0.as_mut().unwrap().destination.route = Route::Terminal(None);
        assert_eq!(delivery.return_support(&terminal), ReturnSupport::OfferOnly);
    }

    #[test]
    fn composed_words_never_also_go_out_as_keys_or_reach_another_app() {
        let (input_method, asked) =
            input_method::testing::attached(|_| CompositionOutcome::Applied);
        let undo = DictationUndo::default();
        undo.compose_with(input_method.compose_in(PREPARED_TARGET).unwrap());
        let mut target = keys();
        target.undo = Some(undo);
        assert!(target.compose("hello").unwrap());
        let next = |front| {
            insert(
                &target,
                (&mut Anchoring::Pending, Post::Segment),
                " there",
                TEST_TIMEOUT,
                &|| false,
                || permitted(Ok(front)),
            )
        };

        assert!(matches!(
            next(PREPARED_TARGET),
            Ok(DeliveryOutcome::Inserted)
        ));
        assert_eq!(asked.lock().unwrap().len(), 2);

        assert!(matches!(
            next(PREPARED_TARGET + 1),
            Err(DeliveryError::TargetChanged)
        ));
        assert_eq!(
            asked.lock().unwrap().last(),
            Some(&CompositionAction::End {
                composition: 1,
                end: CompositionEnd::Keep
            })
        );
    }

    #[test]
    fn a_folder_found_past_the_deadline_is_dropped() {
        let cancel = CancelToken::new();
        let project = PathBuf::from("/Users/a/project");
        let found = || Ok(project.clone());

        let soon = Instant::now() + Duration::from_secs(5);
        assert_eq!(in_time(soon, &cancel, found), Some(project.clone()));

        let ran = Cell::new(false);
        let passed = Instant::now();
        let lookup = || {
            ran.set(true);
            found()
        };
        assert_eq!(in_time(passed, &cancel, lookup), None);
        assert!(!ran.get(), "a lookup past the deadline ran");

        let deadline = Instant::now() + Duration::from_millis(20);
        let slow = || {
            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
            found()
        };
        assert_eq!(in_time(deadline, &cancel, slow), None);
    }

    #[test]
    fn a_field_unread_at_the_start_sends_no_return() {
        let delivery = delivery();
        for away in [false, true] {
            let target = MacOsDeliveryTarget::prepare_with(
                OutputMode::InsertAndSubmit,
                after_first_read(|| {
                    permitted(Ok(if away {
                        PREPARED_TARGET + 1
                    } else {
                        PREPARED_TARGET
                    }))
                }),
                |_| keys(),
                |_| {
                    (
                        Caret::default(),
                        if away {
                            Ok(text_field(1))
                        } else {
                            Err(caret::Refusal::Unreadable("busy"))
                        },
                        Ok(()),
                    )
                },
            )
            .unwrap();
            if away {
                assert_eq!(
                    delivery
                        .destination(&target)
                        .unwrap()
                        .field
                        .spot(&text_field(2)),
                    Some(Spot::Offset(0))
                );
            }
            assert!(matches!(
                delivery.finish(&target, || false),
                Err(DeliveryError::SubmissionUnverified)
            ));
            assert!(matches!(
                delivery.finish(&target, || false),
                Err(DeliveryError::SubmissionSpent)
            ));
        }
    }

    #[test]
    #[cfg(feature = "test-util")]
    fn undo_spends_the_phone_offer_even_when_the_caret_returns_to_its_start() {
        let delivery = delivery();
        let undo = DictationUndo::default();
        let mut prepared = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        prepared.0.as_mut().unwrap().destination.undo = Some(undo.clone());
        let field = std::sync::Arc::new(std::sync::Mutex::new(String::from("Draft: words")));
        undo.record_test_insertion(field.clone(), "words");
        assert_eq!(undo.undo(), crate::delivery::UndoOutcome::Removed);
        assert_eq!(&*field.lock().unwrap(), "Draft: ");
        assert!(matches!(
            delivery.press_return(&prepared, ReturnIntent::Asked, || false),
            Err(DeliveryError::SubmissionSpent)
        ));
    }

    #[test]
    fn a_refused_return_stays_owed() {
        let delivery = delivery();
        let target = prepared(OutputMode::InsertAndSubmit, text_field(1), PREPARED_TARGET);

        assert!(delivery.finish(&target, || false).is_err());
        assert!(!matches!(
            delivery.finish(&target, || false),
            Err(DeliveryError::SubmissionSpent)
        ));
    }

    /// Facts from a machine that permits insertion, with whatever focus the
    /// test wants.
    fn permitted(frontmost: Result<u32, DeliveryError>) -> Facts {
        Facts {
            trust: Trust::Trusted,
            secure_input: false,
            frontmost,
        }
    }

    fn after_first_read(changed: impl Fn() -> Facts) -> impl Fn() -> Facts {
        let first = Cell::new(true);
        move || {
            if first.replace(false) {
                permitted(Ok(PREPARED_TARGET))
            } else {
                changed()
            }
        }
    }

    /// An insertion that is not cancelled, so a test that is about the facts
    /// names only the facts.
    fn insertion(observe: impl Fn() -> Facts) -> Result<DeliveryOutcome, DeliveryError> {
        insert(
            &keys(),
            (&mut Anchoring::Pending, Post::Segment),
            TEST_TRANSCRIPT,
            TEST_TIMEOUT,
            &|| false,
            observe,
        )
    }

    #[test]
    fn transcript_lands_on_the_pasteboard_with_the_concealed_marker() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();

        write_transcript(&pasteboard, TEST_TRANSCRIPT).expect("pasteboard write should succeed");

        let text = pasteboard.stringForType(&NSString::from_str(PLAIN_TEXT_TYPE));
        assert_eq!(
            text.expect("text should be present").to_string(),
            TEST_TRANSCRIPT
        );
        assert!(
            pasteboard
                .stringForType(&NSString::from_str(CONCEALED_TYPE))
                .is_some()
        );
    }

    fn pasteboard_text(pasteboard: &NSPasteboard) -> Option<String> {
        pasteboard
            .stringForType(&NSString::from_str(PLAIN_TEXT_TYPE))
            .map(|text| text.to_string())
    }

    #[test]
    fn a_refused_guard_copies_the_transcript_without_caret_spacing() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();
        let spaced = format!(" {TEST_TRANSCRIPT} ");

        let outcome = insert_or_copy(
            &keys(),
            &mut Anchoring::Pending,
            &spaced,
            TEST_TIMEOUT,
            &|| false,
            || permitted(Ok(PREPARED_TARGET + 1)),
            &pasteboard,
        )
        .expect("the pasteboard should take the transcript");

        assert_eq!(outcome, DeliveryOutcome::Copied);
        assert_eq!(
            pasteboard_text(&pasteboard).as_deref(),
            Some(TEST_TRANSCRIPT)
        );
    }

    #[test]
    fn a_cancel_after_the_refusal_leaves_the_pasteboard_empty() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();

        let result = insert_or_copy(
            &keys(),
            &mut Anchoring::Pending,
            TEST_TRANSCRIPT,
            TEST_TIMEOUT,
            &|| true,
            || permitted(Ok(PREPARED_TARGET + 1)),
            &pasteboard,
        );

        assert!(matches!(result, Err(DeliveryError::Cancelled)));
        assert_eq!(pasteboard_text(&pasteboard), None);
    }

    #[test]
    fn a_withdrawn_grant_beats_every_other_refusal() {
        let result = insertion(|| Facts {
            trust: Trust::Untrusted,
            secure_input: true,
            frontmost: Err(DeliveryError::TargetUnavailable),
        });

        assert!(matches!(result, Err(DeliveryError::InsertionNotPermitted)));
    }

    #[test]
    fn secure_input_in_the_target_app_is_refused() {
        let result = insertion(|| Facts {
            trust: Trust::Trusted,
            secure_input: true,
            frontmost: Ok(PREPARED_TARGET),
        });

        assert!(matches!(result, Err(DeliveryError::SecureInput)));
    }

    #[test]
    fn insertion_stops_when_another_application_took_focus() {
        let result = insertion(|| permitted(Ok(PREPARED_TARGET + 1)));

        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
    }

    #[test]
    fn secure_input_during_the_focus_check_names_itself() {
        let result = guard_with(
            &keys(),
            (&mut Anchoring::Pending, Post::Segment),
            &|| false,
            after_first_read(|| Facts {
                secure_input: true,
                ..permitted(Ok(PREPARED_TARGET))
            }),
            |_| Err(DeliveryError::NoTextField),
        );

        assert!(matches!(result, Err(DeliveryError::SecureInput)));
    }

    #[test]
    fn focus_lost_from_an_unknown_field_cannot_wait_for_it() {
        assert!(matches!(
            focus_lost(&Anchoring::Unavailable, false),
            DeliveryError::TargetUnverified
        ));
        assert!(matches!(
            focus_lost(&Anchoring::Pending, false),
            DeliveryError::TargetChanged
        ));
    }

    #[test]
    fn typed_keys_wait_for_a_text_field_though_none_was_bound() {
        assert!(keys().route.lets_text_wait());
    }

    #[test]
    fn a_terminal_requires_a_readable_selection_even_on_the_first_post() {
        let target = InsertionTarget {
            route: Route::Terminal(None),
            ..keys()
        };
        for shown in [ShownCaret::Unknown, ShownCaret::Blocked] {
            let mut anchoring = Anchoring::Pending;
            let result = guard_with(
                &target,
                (&mut anchoring, Post::Segment),
                &|| false,
                || permitted(Ok(PREPARED_TARGET)),
                |press| {
                    target.check_focus_with(
                        press,
                        || Ok(()),
                        |_, _| {
                            Ok(caret::Focus {
                                shown,
                                ..text_field(1)
                            })
                        },
                        |_| Ok(()),
                    )
                },
            );
            assert!(matches!(
                result,
                Err(DeliveryError::FocusUnreadable | DeliveryError::TextSelected)
            ));
            assert!(matches!(
                anchoring.check(Post::Return),
                Err(DeliveryError::TargetUnverified)
            ));
        }
    }

    #[test]
    fn a_discarded_undo_needs_no_second_web_terminal_read() {
        let undo = DictationUndo::default();
        undo.discard();
        let target = InsertionTarget {
            undo: Some(undo),
            ..keys()
        };
        let mut focus = Some(caret::Focus {
            shown: ShownCaret::Element,
            ..text_field(1)
        });
        let look = target.check_focus_with(
            (&Anchoring::Unavailable, Post::Segment),
            || Ok(()),
            |_, _| focus.take().ok_or(caret::Refusal::Unreadable("timed out")),
            |_| Ok(()),
        );
        assert!(matches!(look, Ok(Some(LastLook::Bind(_)))));
    }

    #[test]
    fn switching_panes_during_the_caret_read_refuses_return() {
        let target = InsertionTarget {
            route: tmux_route(),
            ..keys()
        };
        let mut press = Anchoring::Pending;
        press.start(Ok(text_field(1)), &target.field);
        press.after_typing("go", Observation::OnNextPost);
        let switched = Cell::new(false);
        let pin_checks = Cell::new(0usize);
        let result = target.check_focus_with(
            (&press, Post::Return),
            || {
                pin_checks.set(pin_checks.get() + 1);
                if switched.get() {
                    Err(DeliveryError::TargetChanged)
                } else {
                    Ok(())
                }
            },
            |_, _| {
                switched.set(true);
                Ok(caret::Focus {
                    shown: ShownCaret::Selection(cidre::cf::Range { loc: 2, len: 0 }),
                    ..text_field(1)
                })
            },
            |_| panic!("confirmed focus after the pane changed"),
        );
        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
        assert_eq!(pin_checks.get(), 1);
    }

    fn in_app(bundle_id: &str, route: Route) -> InsertionTarget {
        InsertionTarget {
            application: Some(Application {
                name: String::new(),
                bundle_id: Some(bundle_id.to_owned()),
            }),
            route,
            ..keys()
        }
    }

    fn prepared_in(
        target: InsertionTarget,
        focus: impl Fn() -> caret::Focus,
    ) -> MacOsDeliveryTarget {
        prepared_pinned(target, || Ok(()), focus)
    }

    fn prepared_pinned(
        target: InsertionTarget,
        pin: impl Fn() -> Result<(), DeliveryError>,
        focus: impl Fn() -> caret::Focus,
    ) -> MacOsDeliveryTarget {
        MacOsDeliveryTarget::prepare_with(
            OutputMode::Insert,
            || permitted(Ok(PREPARED_TARGET)),
            |_| target,
            |target| read_in_pin_with(target, pin, |_, _| Ok(focus()), |_, _| Ok(Caret::default())),
        )
        .unwrap()
    }

    fn guard_in(
        target: &MacOsDeliveryTarget,
        post: Post,
        pin: impl Fn() -> Result<(), DeliveryError>,
        focus: impl Fn() -> caret::Focus,
    ) -> Result<(), DeliveryError> {
        let target = target.0.as_ref().unwrap();
        guard_with(
            &target.destination,
            (&mut target.anchoring.borrow_mut(), post),
            &|| false,
            || permitted(Ok(PREPARED_TARGET)),
            |press| {
                target
                    .destination
                    .check_focus_with(press, &pin, |_, _| Ok(focus()), |_| Ok(()))
            },
        )
    }

    const GHOSTTY: &str = "com.mitchellh.ghostty";

    fn screen(element_pid: i32) -> caret::Focus {
        caret::Focus {
            shown: ShownCaret::Ignored,
            ..text_field(element_pid)
        }
    }

    fn plain_ghostty() -> Route {
        Route::Paste(Paste::Ghostty(paste::GhosttyTerminal::for_test()))
    }

    #[test]
    fn ghostty_takes_only_the_persons_return_and_offers_a_phone_one_only_with_its_pane() {
        let routes: [(fn() -> Route, ReturnSupport); 3] = [
            (tmux_route, ReturnSupport::OfferAndIntercept),
            (plain_ghostty, ReturnSupport::InterceptOnly),
            (|| Route::Terminal(None), ReturnSupport::InterceptOnly),
        ];
        for (route, expected) in routes {
            let prepared = prepared_in(in_app(GHOSTTY, route()), || screen(1));
            let target = prepared.0.as_ref().unwrap();
            let support = || delivery().return_support(&prepared);
            assert_eq!(delivery().initial_focus(&prepared), TargetFocus::Ready);
            assert_eq!(support(), expected);

            for text in ["fix", " this"] {
                guard_in(&prepared, Post::Segment, || Ok(()), || screen(1)).unwrap();
                target
                    .anchoring
                    .borrow_mut()
                    .after_typing(text, Observation::OnNextPost);
                assert_eq!(support(), expected);
            }
            // A refused space would drop the Return behind it.
            guard_in(&prepared, Post::ClosingSpace, || Ok(()), || screen(1)).unwrap();
            let own = target.reserve_return(ReturnIntent::Asked).unwrap();
            guard_in(&prepared, own, || Ok(()), || screen(1)).unwrap();
            let automatic = target.reserve_return(ReturnIntent::Automatic).unwrap();
            assert!(matches!(
                guard_in(&prepared, automatic, || Ok(()), || screen(1)),
                Err(DeliveryError::TargetUnverified)
            ));
        }
    }

    #[test]
    fn a_return_in_ghostty_needs_the_pane_and_screen_the_press_started_in() {
        let prepared = prepared_in(in_app(GHOSTTY, tmux_route()), || screen(1));
        let target = prepared.0.as_ref().unwrap();
        let own = target.reserve_return(ReturnIntent::Asked).unwrap();
        let other_pane = guard_in(
            &prepared,
            own,
            || Err(DeliveryError::TargetChanged),
            || screen(1),
        );
        let other_screen = guard_in(&prepared, own, || Ok(()), || screen(2));
        for refused in [other_pane, other_screen] {
            assert!(matches!(refused, Err(DeliveryError::TargetChanged)));
        }
    }

    #[test]
    fn a_return_is_refused_once_focus_leaves_during_the_pin_check() {
        let prepared = prepared_in(in_app(GHOSTTY, tmux_route()), || screen(1));
        let target = prepared.0.as_ref().unwrap();
        let own = target.reserve_return(ReturnIntent::Asked).unwrap();
        let check = |post| {
            let left = Cell::new(false);
            target.destination.check_focus_with(
                (&target.anchoring.borrow(), post),
                || {
                    left.set(true);
                    Ok(())
                },
                |_, _| Ok(screen(1)),
                |_| {
                    if left.get() {
                        Err(caret::Refusal::Changed("focus moved during the read"))
                    } else {
                        Ok(())
                    }
                },
            )
        };

        assert!(matches!(check(own), Err(DeliveryError::TargetChanged)));
        assert!(check(Post::Segment).is_ok(), "text names its terminal");
    }

    #[test]
    fn an_automatic_return_is_refused_alone_only_once_its_text_is_confirmed() {
        let refused = || Err(DeliveryError::SubmissionUnverified);
        let unlanded = |_| Err(DeliveryError::TargetUnverified);
        let field = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        let field = field.0.as_ref().unwrap();

        assert!(matches!(
            field.check_return_with(ReturnIntent::Automatic, refused, |_| Ok(())),
            Err(DeliveryError::SubmissionUnverified)
        ));
        assert!(matches!(
            field.check_return_with(ReturnIntent::Automatic, refused, unlanded),
            Err(DeliveryError::TargetUnverified)
        ));
        let moved = |_| Err(DeliveryError::CaretMoved);
        assert!(matches!(
            field.check_return_with(ReturnIntent::Automatic, refused, moved),
            Err(DeliveryError::TargetUnverified)
        ));
        assert!(matches!(
            field.check_return_with(ReturnIntent::Automatic, || Ok(()), moved),
            Err(DeliveryError::CaretMoved)
        ));
        assert!(
            field
                .check_return_with(ReturnIntent::Asked, refused, |_| Ok(()))
                .is_ok()
        );

        let routes: [(fn() -> Route, bool); 3] = [
            (tmux_route, true),
            (plain_ghostty, true),
            (|| Route::Terminal(None), false),
        ];
        for (route, confirms_text) in routes {
            let prepared = prepared_in(in_app(GHOSTTY, route()), || screen(1));
            let target = prepared.0.as_ref().unwrap();
            let result = target.check_return_with(ReturnIntent::Automatic, || Ok(()), unlanded);
            assert_eq!(
                matches!(result, Err(DeliveryError::SubmissionUnverified)),
                confirms_text
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn ghosttys_own_text_fields_keep_the_caret_checks() {
        let target = prepared_in(in_app(GHOSTTY, Route::Terminal(None)), || text_field(1));

        assert_eq!(delivery().return_support(&target), ReturnSupport::OfferOnly);
        let selected = guard_in(
            &target,
            Post::Segment,
            || Ok(()),
            || caret::Focus {
                shown: ShownCaret::Selection(cidre::cf::Range { loc: 0, len: 3 }),
                ..text_field(1)
            },
        );
        assert!(matches!(selected, Err(DeliveryError::TextSelected)));
    }

    #[test]
    fn a_return_after_leaving_copy_mode_ends_a_press_that_started_in_it() {
        let routes: [(fn() -> Route, bool); 2] = [(tmux_route, true), (plain_ghostty, false)];
        for (route, knows_pane) in routes {
            for speech in [true, false] {
                let prepared = prepared_pinned(
                    in_app(GHOSTTY, route()),
                    || Err(DeliveryError::TargetChanged),
                    || screen(1),
                );
                let support = delivery().return_support(&prepared);
                assert_eq!(delivery().initial_focus(&prepared), TargetFocus::Blocked);
                assert!(support.intercepts());
                assert_eq!(support.offers(), knows_pane);
                if speech {
                    guard_in(&prepared, Post::Segment, || Ok(()), || screen(1)).unwrap();
                }
                let own = prepared
                    .0
                    .as_ref()
                    .unwrap()
                    .reserve_return(ReturnIntent::Asked)
                    .unwrap();
                if !speech && !knows_pane {
                    assert!(matches!(
                        guard_in(&prepared, own, || Ok(()), || screen(1)),
                        Err(DeliveryError::TargetUnverified)
                    ));
                    continue;
                }
                assert!(matches!(
                    guard_in(
                        &prepared,
                        own,
                        || Err(DeliveryError::TargetChanged),
                        || screen(1)
                    ),
                    Err(DeliveryError::TargetChanged)
                ));
                guard_in(&prepared, own, || Ok(()), || screen(1)).unwrap();
            }
        }
    }

    #[test]
    fn return_never_follows_words_into_a_pane_from_another_text_area() {
        let beside = || caret::Focus {
            shown: ShownCaret::Selection(cidre::cf::Range { loc: 40, len: 0 }),
            ..text_field(1)
        };
        let prepared = prepared_in(in_app("com.googlecode.iterm2", tmux_route()), beside);
        let target = prepared.0.as_ref().unwrap();
        guard_in(&prepared, Post::Segment, || Ok(()), beside).unwrap();
        target
            .anchoring
            .borrow_mut()
            .after_typing("fix", Observation::OnNextPost);

        assert_eq!(
            delivery().return_support(&prepared),
            ReturnSupport::OfferOnly
        );
        let own = target.reserve_return(ReturnIntent::Asked).unwrap();
        let look = target.destination.check_focus_with(
            (&target.anchoring.borrow(), own),
            || Ok(()),
            |_, _| Ok(beside()),
            |_| Ok(()),
        );
        assert!(matches!(look, Err(DeliveryError::TargetUnverified)));
    }

    fn tmux_route() -> Route {
        Route::Tmux(paste::TmuxPane::for_test(
            PathBuf::new(),
            PathBuf::new(),
            1,
            "%0".into(),
            2,
        ))
    }

    #[test]
    fn following_a_caret_requires_both_the_surface_and_the_pin() {
        let mut prepared = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        let target = prepared.0.as_mut().unwrap();
        target.destination.route = tmux_route();
        let follow = |switched, shown| {
            let read = Cell::new(false);
            follow_caret_with(
                target,
                || permitted(Ok(PREPARED_TARGET)),
                |destination| {
                    read_in_pin_with(
                        destination,
                        || {
                            if switched && read.get() {
                                Err(DeliveryError::TargetChanged)
                            } else {
                                Ok(())
                            }
                        },
                        |_, _| {
                            read.set(true);
                            Ok(caret::Focus {
                                shown,
                                ..text_field(1)
                            })
                        },
                        |_, _| Ok(Caret::default()),
                    )
                },
            )
        };
        assert!(matches!(
            follow(true, text_field(1).shown),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            follow(false, ShownCaret::Unknown),
            Err(DeliveryError::FocusUnreadable)
        ));
        assert!(matches!(follow(false, text_field(1).shown), Ok(None)));
    }

    #[test]
    fn a_pinned_paste_reads_surrounding_text_only_at_a_bare_caret() {
        let target = InsertionTarget {
            route: tmux_route(),
            ..keys()
        };
        let read = |len| {
            read_in_pin_with(
                &target,
                || Ok(()),
                |_, _| {
                    Ok(caret::Focus {
                        shown: ShownCaret::Selection(cidre::cf::Range { loc: 3, len }),
                        ..text_field(1)
                    })
                },
                |_, _| {
                    assert_eq!(len, 0, "read around a selection the paste cannot replace");
                    Ok(Caret::between("one", "two"))
                },
            )
        };
        assert_eq!(read(0).0, Caret::between("one", "two"));
        let (caret, focus, _) = read(2);
        assert_eq!(caret, Caret::default());
        assert_eq!(focus.unwrap().shown, ShownCaret::Blocked);
    }

    #[test]
    fn a_terminal_takes_no_typed_line_break() {
        let terminal = Route::Terminal(None);

        assert!(matches!(
            terminal.send(
                PREPARED_TARGET,
                "Run this:\nnpm cache clean --force",
                TEST_TIMEOUT
            ),
            Err(Undelivered::Refused(DeliveryError::LineBreakInTerminal))
        ));
    }

    #[test]
    fn a_terminal_takes_no_typed_paragraph_separator() {
        let terminal = Route::Terminal(None);

        assert!(matches!(
            terminal.send(
                PREPARED_TARGET,
                "Run this:\u{2029}rm -r build",
                TEST_TIMEOUT
            ),
            Err(Undelivered::Refused(DeliveryError::LineBreakInTerminal))
        ));
    }

    #[test]
    fn line_breaks_left_unpasted_are_copied_without_caret_spacing() {
        let pasteboard = NSPasteboard::pasteboardWithUniqueName();

        // `u32::MAX` exceeds `pid_t`, so `press_paste` misses before messaging any app.
        let outcome = paste_through_clipboard(
            u32::MAX,
            " Run this:\nnpm cache clean --force ",
            &pasteboard,
        )
        .expect("the pasteboard should take the text");

        assert_eq!(outcome, DeliveryOutcome::Copied);
        assert_eq!(
            pasteboard_text(&pasteboard).as_deref(),
            Some("Run this:\nnpm cache clean --force")
        );
    }

    #[test]
    fn a_pinned_terminal_lets_text_wait_though_its_field_is_unknown() {
        assert!(matches!(
            focus_lost(&Anchoring::Unavailable, true),
            DeliveryError::TargetChanged
        ));
    }

    #[test]
    fn a_password_field_in_another_app_reads_as_focus_lost() {
        let result = insertion(|| Facts {
            trust: Trust::Trusted,
            secure_input: true,
            frontmost: Ok(PREPARED_TARGET + 1),
        });

        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
    }

    #[test]
    fn an_unreadable_front_process_reads_as_focus_lost() {
        let result = insertion(|| permitted(Err(DeliveryError::TargetUnavailable)));

        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
    }

    #[test]
    fn a_first_read_from_behind_spends_the_choice_but_keeps_the_press_unbound() {
        let mut anchoring = Anchoring::Pending;

        let (_, focus) = read_caret_with(
            &keys(),
            &mut anchoring,
            || permitted(Ok(1)),
            |_| (Caret::default(), Ok(text_field(1)), Ok(())),
        );

        assert_eq!(focus, TargetFocus::Unknown);
        assert!(matches!(anchoring, Anchoring::Away));
        assert!(matches!(
            focus_lost(&anchoring, false),
            DeliveryError::TargetChanged
        ));
        assert!(matches!(
            anchoring.check(Post::Return),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn initial_focus_distinguishes_paste_routes_key_routes_and_timeouts() {
        let pane = |blocked| {
            paste::TmuxPane::for_test(PathBuf::new(), PathBuf::new(), 1, "%0".into(), 2)
                .with_initially_blocked(blocked)
        };
        let blocked_tmux = Route::Tmux(pane(true));
        let tmux_route = Route::Tmux(pane(false));
        let field_route = Route::Field(None);
        let pinned = InsertionTarget {
            route: Route::Tmux(pane(false)),
            ..keys()
        };
        let selected = pinned.surface().check(caret::Focus {
            shown: ShownCaret::Selection(cidre::cf::Range { loc: 0, len: 2 }),
            ..text_field(1)
        });
        for (route, in_front, pin, focus, expected) in [
            (
                &blocked_tmux,
                true,
                Err(DeliveryError::TargetUnavailable),
                Ok(text_field(1)),
                TargetFocus::Blocked,
            ),
            (
                &tmux_route,
                true,
                Ok(()),
                Ok(text_field(1)),
                TargetFocus::Ready,
            ),
            (&tmux_route, true, Ok(()), selected, TargetFocus::Blocked),
            (
                &tmux_route,
                true,
                Err(DeliveryError::TargetUnavailable),
                Ok(text_field(1)),
                TargetFocus::Unknown,
            ),
            (
                &tmux_route,
                false,
                Err(DeliveryError::TargetChanged),
                Ok(text_field(1)),
                TargetFocus::Unknown,
            ),
            (
                &field_route,
                true,
                Ok(()),
                Err(caret::Refusal::Changed("caret moved")),
                TargetFocus::Blocked,
            ),
            (
                &field_route,
                true,
                Ok(()),
                Err(caret::Refusal::NoText("web page")),
                TargetFocus::Blocked,
            ),
            (
                &field_route,
                true,
                Ok(()),
                Err(caret::Refusal::Unreadable("busy")),
                TargetFocus::Unknown,
            ),
            (
                &field_route,
                true,
                Ok(()),
                Ok(past_popup()),
                TargetFocus::Blocked,
            ),
        ] {
            assert_eq!(initial_focus(route, in_front, &pin, &focus), expected);
        }
    }

    fn past_popup() -> caret::Focus {
        caret::Focus {
            popup_open: true,
            ..text_field(1)
        }
    }

    #[test]
    fn a_post_remembers_whether_a_suggestion_was_highlighted() {
        let target = keys();
        for expected in [true, false] {
            let look = target.check_focus_with(
                (&Anchoring::Pending, Post::Segment),
                || Ok(()),
                |_, _| {
                    Ok(caret::Focus {
                        popup_open: expected,
                        ..text_field(1)
                    })
                },
                |_| Ok(()),
            );
            assert!(look.is_ok());
            assert_eq!(target.popup_open.get(), Some(expected));
        }
    }

    #[test]
    fn no_event_past_a_suggestion_ends_in_a_mark_that_letters_follow() {
        for (text, expected) in [
            (
                "go there my friends, okay?!",
                &["go there my friends", ", okay", "?!"][..],
            ),
            (". And", &[". And"]),
            (".", &["."]),
            ("café…", &["café…"]),
        ] {
            let parts = split_before_marks(text);
            assert_eq!(parts, expected);
            assert_eq!(parts.concat(), text);
        }
    }

    #[test]
    fn a_cancel_during_the_focus_read_types_nothing() {
        let mut anchoring = Anchoring::Pending;
        let cancelled = Cell::new(false);

        let result = guard_with(
            &keys(),
            (&mut anchoring, Post::Segment),
            &|| cancelled.get(),
            || permitted(Ok(PREPARED_TARGET)),
            |_| {
                cancelled.set(true);
                Ok(Some(LastLook::Bind(text_field(1))))
            },
        );

        assert!(matches!(result, Err(DeliveryError::Cancelled)));
        assert!(!matches!(anchoring, Anchoring::Anchored(_)));
    }

    #[test]
    fn an_app_left_during_the_anchor_check_names_the_switch() {
        // An unbound press refuses the closing space.
        let mut anchoring = Anchoring::Pending;

        let result = guard_with(
            &keys(),
            (&mut anchoring, Post::ClosingSpace),
            &|| false,
            after_first_read(|| permitted(Ok(PREPARED_TARGET + 1))),
            |_| panic!("the focus read ran after a refused anchor check"),
        );

        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
    }

    #[test]
    fn a_cancel_skips_the_focus_read() {
        let mut anchoring = Anchoring::Pending;

        let result = guard_with(
            &keys(),
            (&mut anchoring, Post::Segment),
            &|| true,
            || permitted(Ok(PREPARED_TARGET)),
            |_| panic!("the focus read ran after a cancel"),
        );

        assert!(matches!(result, Err(DeliveryError::Cancelled)));
    }

    fn text_field(element_pid: i32) -> caret::Focus {
        caret::Focus {
            application: cidre::ax::UiElement::with_app_pid(1),
            element: cidre::ax::UiElement::with_app_pid(element_pid),
            shown: caret::ShownCaret::Selection(cidre::cf::Range { loc: 0, len: 0 }),
            popup: PopupFocus::Field,
            popup_open: false,
        }
    }

    #[test]
    fn recording_caret_follows_only_the_field_delivery_binds() {
        let prepared = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);
        let delivery = delivery();
        let destination = delivery.destination(&prepared).unwrap();
        let mut focus = text_field(1);
        let elsewhere = text_field(2);
        assert_eq!(destination.field.spot(&elsewhere), None);
        focus.shown = caret::ShownCaret::Selection(cidre::cf::Range { loc: 8, len: 0 });
        assert_eq!(destination.field.spot(&focus), Some(Spot::Offset(8)));
        focus.shown = caret::ShownCaret::Selection(cidre::cf::Range { loc: 8, len: 3 });
        assert_eq!(destination.field.spot(&focus), None);
        focus.shown = caret::ShownCaret::Unknown;
        assert_eq!(destination.field.spot(&focus), None);
    }

    #[test]
    fn recording_caret_respects_a_late_binding() {
        let destination = keys();
        let mut anchoring = Anchoring::Unavailable;
        guard_with(
            &destination,
            (&mut anchoring, Post::Segment),
            &|| false,
            || permitted(Ok(PREPARED_TARGET)),
            |_| Ok(Some(LastLook::Bind(text_field(1)))),
        )
        .unwrap();
        let elsewhere = text_field(2);
        assert_eq!(destination.field.spot(&elsewhere), None);
        assert_eq!(
            destination.field.spot(&text_field(1)),
            Some(Spot::Offset(0))
        );
    }

    #[test]
    fn a_field_found_while_its_app_lost_focus_stays_unbound() {
        let mut anchoring = Anchoring::Pending;

        let result = guard_with(
            &keys(),
            (&mut anchoring, Post::Segment),
            &|| false,
            after_first_read(|| permitted(Ok(PREPARED_TARGET + 1))),
            |_| Ok(Some(LastLook::Bind(text_field(1)))),
        );

        assert!(matches!(result, Err(DeliveryError::TargetChanged)));
        assert!(!matches!(anchoring, Anchoring::Anchored(_)));
    }

    #[test]
    fn the_app_in_front_is_judged_before_the_caret() {
        let mut away = Anchoring::Pending;
        let mut here = Anchoring::Pending;

        let left = guard_with(
            &keys(),
            (&mut away, Post::Return),
            &|| false,
            || permitted(Ok(PREPARED_TARGET + 1)),
            |_| Ok(None),
        );
        let unbound = guard_with(
            &keys(),
            (&mut here, Post::Return),
            &|| false,
            || permitted(Ok(PREPARED_TARGET)),
            |_| Ok(None),
        );

        assert!(matches!(left, Err(DeliveryError::TargetChanged)));
        assert!(matches!(unbound, Err(DeliveryError::TargetUnverified)));
    }

    #[test]
    fn an_app_that_never_answers_accessibility_takes_no_keys() {
        // Secure input blocks the request before the Accessibility read.
        if secure_input_enabled() {
            return;
        }
        let target = InsertionTarget {
            process: std::process::id(),
            ..keys()
        };
        let result = target.check_focus((&Anchoring::Pending, Post::Segment));

        assert!(matches!(result, Err(DeliveryError::FocusUnreadable)));
    }

    #[test]
    fn deliver_rejects_an_already_cancelled_request() {
        let delivery = delivery();
        let target = prepared(OutputMode::Insert, text_field(1), PREPARED_TARGET);

        let result = delivery.deliver(&target, TEST_TRANSCRIPT, || true);

        assert!(matches!(result, Err(DeliveryError::Cancelled)));
    }

    #[test]
    fn chunks_hold_at_most_one_event_worth_of_units() {
        let text = "a".repeat(UNITS_PER_EVENT * 2 + 1);

        let chunks = unicode_chunks(&text);

        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|chunk| chunk.len() <= UNITS_PER_EVENT));
        assert_eq!(chunks.concat(), text.encode_utf16().collect::<Vec<_>>());
    }

    #[test]
    fn chunks_never_split_a_surrogate_pair() {
        // The emoji straddles the boundary: 19 units, then a two-unit character.
        let text = format!("{}🙂", "a".repeat(UNITS_PER_EVENT - 1));

        let chunks = unicode_chunks(&text);

        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), UNITS_PER_EVENT - 1);
        assert_eq!(chunks[1], "🙂".encode_utf16().collect::<Vec<_>>());
    }
}
