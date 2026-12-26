//! Pasting into a terminal through its own paste path, so a program that
//! asked for bracketed paste reads the text as text.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{ax, cf, os};

use super::terminal::cursor::{Lease, Target};
use super::{RecordingField, Surface, Undelivered, element, terminal};
use crate::delivery::{CaretSample, CaretUpdate, CaretWatch, DeliveryError, TargetFocus};

mod focus;
mod ghostty;
mod key_window;
mod scripting;
mod tmux;
pub(super) use ghostty::Terminal as GhosttyTerminal;
pub(super) use tmux::Pane as TmuxPane;

#[derive(Clone, Copy)]
pub(super) enum BackspaceError {
    Refused(&'static str),
    Unconfirmed(&'static str),
}

impl BackspaceError {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Refused(reason) | Self::Unconfirmed(reason) => reason,
        }
    }
}

pub(super) fn is_terminal(bundle_id: &str) -> bool {
    tmux::Host::of(bundle_id).is_some()
        || matches!(
            bundle_id,
            ghostty::BUNDLE_ID
                | "co.zeit.hyper"
                | "com.github.wez.wezterm"
                | "dev.warp.Warp-Preview"
                | "dev.warp.Warp-Stable"
                | "io.alacritty"
                | "net.kovidgoyal.kitty"
                | "org.alacritty"
        )
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Unpasted {
    /// Paste wasn't pressed, so nothing reached the app.
    Missed(&'static str),
    /// Pressing Paste didn't confirm or refuse, so the app may still paste.
    Uncertain,
}

impl From<&'static str> for Unpasted {
    fn from(reason: &'static str) -> Self {
        Self::Missed(reason)
    }
}

/// Finds Paste by its ⌘V menu shortcut so keyboard layout and language don't
/// matter.
pub(super) fn press_paste(process: u32, deadline: Instant) -> Result<(), Unpasted> {
    let process = i32::try_from(process).map_err(|_| "process id out of range")?;
    let application = ax::UiElement::with_app_pid(process);
    element::limit(&application, deadline)?;
    let bar = application
        .attr_value(ax::attr::menu_bar())
        .map_err(|_| "menu bar unreadable")?;
    let bar = element::ui_element(&bar).ok_or("menu bar is not an element")?;
    let titles = children(bar, deadline)?;
    for title in elements(&titles) {
        let menus = children(title, deadline)?;
        for menu in elements(&menus) {
            let items = children(menu, deadline)?;
            for item in elements(&items) {
                if is_paste(item, deadline)? {
                    check_enabled(item, deadline)?;
                    element::limit(item, deadline)?;
                    return item
                        .perform_action(ax::action::press())
                        .map_err(press_error);
                }
            }
        }
    }
    Err(Unpasted::Missed("no Paste menu item"))
}

fn children(
    element: &ax::UiElement,
    deadline: Instant,
) -> Result<cidre::arc::R<cf::Type>, &'static str> {
    element::limit(element, deadline)?;
    element
        .attr_value(ax::attr::children())
        .map_err(|_| "menu unreadable")
}

fn elements(list: &cf::Type) -> impl Iterator<Item = &ax::UiElement> {
    element::items(list)
        .into_iter()
        .flatten()
        .filter_map(element::ui_element)
}

fn is_paste(item: &ax::UiElement, deadline: Instant) -> Result<bool, &'static str> {
    element::limit(item, deadline)?;
    let Ok(key) = item.attr_value(ax::Attr::with_string(cf::str!(c"AXMenuItemCmdChar"))) else {
        return Ok(false);
    };
    if !key
        .try_as_string()
        .is_some_and(|key| key.equal(cf::str!(c"V")))
    {
        return Ok(false);
    }
    // Zero is ⌘ alone.
    Ok(item
        .attr_value(ax::Attr::with_string(cf::str!(c"AXMenuItemCmdModifiers")))
        .ok()
        .and_then(|modifiers| modifiers.try_as_number().and_then(cf::Number::to_i64))
        == Some(0))
}

fn check_enabled(item: &ax::UiElement, deadline: Instant) -> Result<(), &'static str> {
    element::limit(item, deadline)?;
    match item.attr_value(ax::attr::enabled()) {
        Ok(enabled) if is_disabled(&enabled) => Err("Paste menu item is disabled"),
        Ok(_) => Ok(()),
        Err(error) if element::is_absent(error) => Ok(()),
        Err(_) => Err("Paste menu item state unreadable"),
    }
}

fn is_disabled(value: &cf::Type) -> bool {
    value.get_type_id() == cf::Boolean::type_id() && value.equal(cf::Boolean::value_false())
}

fn press_error(error: os::Error) -> Unpasted {
    match error {
        ax::err::ACTION_UNSUPPORTED => Unpasted::Missed("Paste menu item does not press"),
        ax::err::API_DISABLED => Unpasted::Missed("accessibility disabled"),
        ax::err::INVALID_UI_ELEMENT => Unpasted::Missed("Paste menu item is gone"),
        ax::err::NOT_IMPLEMENTED => Unpasted::Missed("app does not support accessibility"),
        ax::err::ILLEGAL_ARGUMENT => Unpasted::Missed("Paste press argument invalid"),
        _ => Unpasted::Uncertain,
    }
}

#[derive(Clone)]
pub(super) enum Paste {
    Ghostty(ghostty::Terminal),
    Tmux(tmux::Pane),
}

enum Cursor {
    Tmux(Box<TmuxCursor>),
    Ghostty(u32, ghostty::Terminal),
}

struct TmuxCursor {
    focus: PaneFocus,
    target: Target,
    lease: LeaseState,
}

enum LeaseState {
    Pending,
    Active(Lease),
    Disabled,
}

impl TmuxCursor {
    fn new(focus: PaneFocus, target: Target) -> Self {
        Self {
            focus,
            target,
            lease: LeaseState::Pending,
        }
    }

    fn suspend_or_disable(&mut self, cancel: &CancelToken) {
        if let LeaseState::Active(lease) = &mut self.lease
            && !lease.track(false, Instant::now() + CURSOR_BUDGET, cancel)
        {
            self.lease = LeaseState::Disabled;
        }
    }

    fn step(
        &mut self,
        in_front: &impl Fn() -> bool,
        field_focus: impl FnOnce() -> TargetFocus,
        watch: CaretWatch,
        cancel: &CancelToken,
    ) -> Option<CaretSample> {
        if !watch.shows_cursor() {
            self.lease = LeaseState::Disabled;
        }
        if !watch.checks_focus() && matches!(self.lease, LeaseState::Disabled) {
            return Some(self.sample(TargetFocus::Unknown));
        }
        if !in_front() {
            self.suspend_or_disable(cancel);
            return Some(self.sample(TargetFocus::Unknown));
        }
        let checked = self.focus.check_pane(&self.target, cancel);
        if cancel.is_cancelled() {
            return None;
        }
        // Check frontmost again after the lookup so switching apps mid-check
        // cannot mark the terminal blocked.
        if !in_front() {
            self.suspend_or_disable(cancel);
            return Some(self.sample(TargetFocus::Unknown));
        }
        self.update(lookup_focus(checked), field_focus, watch, cancel)
    }

    fn update(
        &mut self,
        pane: TargetFocus,
        field_focus: impl FnOnce() -> TargetFocus,
        watch: CaretWatch,
        cancel: &CancelToken,
    ) -> Option<CaretSample> {
        let focus = if pane == TargetFocus::Ready {
            field_focus()
        } else {
            pane
        };
        if cancel.is_cancelled() {
            return None;
        }
        if watch.shows_cursor() {
            let lease_deadline = Instant::now() + CURSOR_BUDGET;
            match (&mut self.lease, focus) {
                (LeaseState::Active(lease), TargetFocus::Ready | TargetFocus::Blocked) => {
                    if !lease.track(focus == TargetFocus::Ready, lease_deadline, cancel) {
                        self.lease = LeaseState::Disabled;
                    }
                }
                (LeaseState::Pending, TargetFocus::Ready) => {
                    self.lease = match self.target.clone().acquire(lease_deadline, cancel) {
                        Some(lease) => LeaseState::Active(lease),
                        None => LeaseState::Disabled,
                    };
                }
                (LeaseState::Active(_), TargetFocus::Unknown)
                | (LeaseState::Pending, TargetFocus::Blocked | TargetFocus::Unknown)
                | (LeaseState::Disabled, _) => {}
            }
        }
        if cancel.is_cancelled() {
            return None;
        }
        Some(self.sample(focus))
    }

    fn sample(&self, focus: TargetFocus) -> CaretSample {
        let caret = match self.lease {
            LeaseState::Pending | LeaseState::Active(_) => CaretUpdate::Native,
            LeaseState::Disabled => CaretUpdate::Unavailable,
        };
        CaretSample { caret, focus }
    }
}

fn lookup_focus(result: Result<(), focus::Lookup>) -> TargetFocus {
    match result {
        Ok(()) => TargetFocus::Ready,
        Err(focus::Lookup::Elsewhere(_) | focus::Lookup::Refused(_)) => TargetFocus::Blocked,
        Err(focus::Lookup::Unanswered(_)) => TargetFocus::Unknown,
    }
}

const CURSOR_BUDGET: Duration = Duration::from_millis(250);

#[derive(Clone)]
struct PaneFocus {
    process: u32,
    tty: String,
    tab: PinnedTab,
}

#[derive(Clone)]
enum PinnedTab {
    Ghostty(String),
    Tmux(tmux::Host),
}

impl PaneFocus {
    fn check(
        &self,
        client: &terminal::Client,
        until: impl Fn() -> Instant,
    ) -> Result<(), focus::Lookup> {
        let target = scripting::target(self.process).map_err(focus::Lookup::Unanswered)?;
        let focused = match &self.tab {
            PinnedTab::Ghostty(id) => ghostty::confirmed_id(&target, self.process, until)? == *id,
            PinnedTab::Tmux(host) => {
                tmux::confirmed_tty(*host, &target, self.process, until)? == self.tty
            }
        };
        if !focused || !client.is_in_front(&self.tty) {
            return Err(focus::Lookup::Elsewhere(
                "the tmux client isn't in front on the focused tab",
            ));
        }
        Ok(())
    }

    fn check_pane(&self, pane: &Target, cancel: &CancelToken) -> Result<(), focus::Lookup> {
        if cancel.is_cancelled() {
            return Err(focus::Lookup::Unanswered("recording stopped"));
        }
        let until = || {
            if cancel.is_cancelled() {
                Instant::now()
            } else {
                Instant::now() + CURSOR_BUDGET
            }
        };
        self.check(&pane.client, until)?;
        let current = tmux::input_pane(&pane.client, &pane.socket, pane.server, until(), cancel)?;
        if current != pane.pane {
            return Err(focus::Lookup::Elsewhere("another tmux pane has focus"));
        }
        Ok(())
    }
}

/// How the app in front takes text.
pub(super) enum Front {
    Paste(Paste),
    Keys(Tab),
}

/// What an app that takes typed keys says of its focused tab.
pub(super) enum Tab {
    Unnamed,
    /// A tab with no trusted tmux client in front, by its tty.
    Shell(String),
    /// A tab whose tmux pane wasn't pinned. The pane tmux shows later may
    /// not be the one the press started in.
    UnpinnedPane,
}

impl From<tmux::Unpinned> for Tab {
    fn from(unpinned: tmux::Unpinned) -> Self {
        match unpinned {
            tmux::Unpinned::NoTmux { tty } => Self::Shell(tty),
            tmux::Unpinned::PaneUnknown(_) => Self::UnpinnedPane,
            tmux::Unpinned::Refused(_) => Self::Unnamed,
        }
    }
}

impl Front {
    /// Keys go with no warning when there is no paste path, or no trusted
    /// tmux client in front. Any other refusal is warned about here.
    pub(super) fn of(process: u32, bundle_id: &str) -> Self {
        let refused = |reason| {
            tracing::warn!(
                reason,
                "the terminal takes typed keys, which Vim modes may run as commands"
            );
        };
        if bundle_id == ghostty::BUNDLE_ID {
            return match ghostty::Terminal::focused(process) {
                Ok(terminal) => {
                    let deadline = Instant::now() + Duration::from_millis(100);
                    Self::Paste(match terminal.pane(process, deadline) {
                        Some(pane) => Paste::Tmux(pane),
                        None => Paste::Ghostty(terminal),
                    })
                }
                Err(reason) => {
                    refused(reason);
                    Self::Keys(Tab::Unnamed)
                }
            };
        }
        let Some(host) = tmux::Host::of(bundle_id) else {
            return Self::Keys(Tab::Unnamed);
        };
        match tmux::Pane::focused(host, process) {
            Ok(pane) => Self::Paste(Paste::Tmux(pane)),
            Err(unpinned) => {
                if let tmux::Unpinned::PaneUnknown(reason) | tmux::Unpinned::Refused(reason) =
                    unpinned
                {
                    refused(reason);
                }
                Self::Keys(Tab::from(unpinned))
            }
        }
    }
}

impl Paste {
    pub(super) fn recording_cursor(
        &self,
        process: u32,
        field: Arc<RecordingField>,
    ) -> impl FnMut(&dyn Fn() -> bool, &CancelToken, CaretWatch) -> Option<CaretSample> + use<>
    {
        let mut cursor = Some(match self {
            Self::Ghostty(terminal) => Cursor::Ghostty(process, terminal.clone()),
            Self::Tmux(pane) => Cursor::Tmux(Box::new(pane.clone().into_cursor())),
        });
        move |in_front, cancel, watch| {
            if cancel.is_cancelled() {
                cursor = None;
                return None;
            }
            let field_focus = || field.look(process, Surface::Paste, false, in_front).focus;
            let sample = match cursor.as_mut()? {
                Cursor::Tmux(tmux) => tmux.step(&in_front, field_focus, watch, cancel),
                Cursor::Ghostty(process, terminal) => {
                    if !watch.checks_focus() || !in_front() {
                        Some(CaretSample {
                            caret: CaretUpdate::Unavailable,
                            focus: TargetFocus::Unknown,
                        })
                    } else {
                        let checked = terminal.check_focus(*process, CURSOR_BUDGET, cancel);
                        if cancel.is_cancelled() {
                            None
                        } else {
                            let focus = if !in_front() {
                                TargetFocus::Unknown
                            } else if checked.is_ok() {
                                field_focus()
                            } else {
                                lookup_focus(checked)
                            };
                            Some(CaretSample {
                                caret: CaretUpdate::Unavailable,
                                focus,
                            })
                        }
                    }
                }
            };
            if sample.is_none() || cancel.is_cancelled() {
                cursor = None;
                return None;
            }
            sample
        }
    }

    /// A terminal surface alone can't tell which pane will receive a paste.
    pub(super) fn pins_target(&self) -> bool {
        matches!(self, Self::Tmux(_))
    }

    pub(super) fn paces_letters(&self) -> bool {
        matches!(self, Self::Tmux(pane) if pane.is_ghostty())
    }

    pub(super) fn working_folder(
        &self,
        process: u32,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<PathBuf, &'static str> {
        match self {
            Self::Ghostty(terminal) => terminal.working_folder(process, deadline, cancel),
            Self::Tmux(pane) => pane.working_folder(deadline, cancel),
        }
    }

    pub(super) fn check_pin(&self, process: u32) -> Result<(), DeliveryError> {
        match self {
            Self::Ghostty(terminal) => terminal.check_pin(process),
            Self::Tmux(pane) => pane.check_pin(),
        }
    }

    pub(super) fn send(
        &self,
        process: u32,
        text: &str,
        timeout: Duration,
    ) -> Result<(), Undelivered> {
        match self {
            Self::Ghostty(terminal) => terminal.paste(process, text, timeout),
            Self::Tmux(pane) => pane.paste(text, timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabling_the_cursor_lease_keeps_pane_and_field_focus_checks() {
        let mut cursor =
            TmuxPane::for_test(PathBuf::new(), PathBuf::new(), 1, "%0".into(), 2).into_cursor();
        cursor.lease = LeaseState::Disabled;
        let cancel = CancelToken::new();
        let recording = cursor
            .step(
                &|| panic!("no native cursor or focus check requested"),
                || panic!("no field check requested"),
                CaretWatch::RecordingOnly,
                &cancel,
            )
            .unwrap();
        assert!(matches!(recording.caret, CaretUpdate::Unavailable));
        for watch in [CaretWatch::RecordingAndFocus, CaretWatch::FocusOnly] {
            for (pane, field) in [
                (TargetFocus::Blocked, TargetFocus::Ready),
                (TargetFocus::Ready, TargetFocus::Blocked),
            ] {
                let sample = cursor.update(pane, || field, watch, &cancel).unwrap();
                assert_eq!(sample.focus, TargetFocus::Blocked);
            }
        }
    }

    #[test]
    fn a_blocked_field_never_activates_the_pinned_panes_cursor() {
        for watch in [CaretWatch::RecordingAndFocus, CaretWatch::RecordingOnly] {
            let mut cursor =
                TmuxPane::for_test(PathBuf::new(), PathBuf::new(), 1, "%0".into(), 2).into_cursor();
            let sample = cursor
                .update(
                    TargetFocus::Ready,
                    || TargetFocus::Blocked,
                    watch,
                    &CancelToken::new(),
                )
                .unwrap();
            assert_eq!(sample.focus, TargetFocus::Blocked);
            assert!(matches!(cursor.lease, LeaseState::Pending));
        }
    }

    #[test]
    fn terminals_that_take_typed_keys_count_as_terminals() {
        for bundle_id in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "net.kovidgoyal.kitty",
            "org.alacritty",
            ghostty::BUNDLE_ID,
        ] {
            assert!(is_terminal(bundle_id), "{bundle_id}");
        }
        assert!(!is_terminal("com.apple.TextEdit"));
    }

    #[test]
    fn immediate_press_refusals_miss_while_ambiguous_failures_stay_uncertain() {
        for error in [
            ax::err::ACTION_UNSUPPORTED,
            ax::err::API_DISABLED,
            ax::err::INVALID_UI_ELEMENT,
            ax::err::NOT_IMPLEMENTED,
            ax::err::ILLEGAL_ARGUMENT,
        ] {
            assert!(
                matches!(press_error(error), Unpasted::Missed(_)),
                "{error:?}"
            );
        }
        for error in [ax::err::CANNOT_COMPLETE, ax::err::FAILURE] {
            assert_eq!(press_error(error), Unpasted::Uncertain, "{error:?}");
        }
    }

    #[test]
    fn lookup_focus_maps_elsewhere_and_refused_to_blocked_and_unanswered_to_unknown() {
        assert_eq!(lookup_focus(Ok(())), TargetFocus::Ready);
        assert_eq!(
            lookup_focus(Err(focus::Lookup::Elsewhere("copy mode"))),
            TargetFocus::Blocked
        );
        assert_eq!(
            lookup_focus(Err(focus::Lookup::Refused("input off"))),
            TargetFocus::Blocked
        );
        assert_eq!(
            lookup_focus(Err(focus::Lookup::Unanswered("timed out"))),
            TargetFocus::Unknown
        );
    }

    #[test]
    fn only_a_false_boolean_marks_paste_disabled() {
        assert!(is_disabled(cf::Boolean::value_false()));
        assert!(!is_disabled(cf::Boolean::value_true()));
        assert!(!is_disabled(&cf::Number::from_i64(0)));
        assert!(!is_disabled(cf::str!(c"false")));
    }
}
