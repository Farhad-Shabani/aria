//! Pasting into a terminal through its own paste path, so a program that
//! asked for bracketed paste reads the text as text.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{ax, cf, os};

use super::terminal::cursor::{Lease, Target};
use super::{Undelivered, element, terminal};
use crate::delivery::DeliveryError;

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

/// Only Ghostty reports highlighted screen text as an unsettable selection,
/// and `(0, 0)` once nothing is highlighted. kitty reports an input method's
/// composition as an unsettable selection too, where Return commits it.
pub(super) fn screen_highlight_fixed_caret(bundle_id: &str) -> Option<cf::Index> {
    (bundle_id == ghostty::BUNDLE_ID).then_some(0)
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
    Pending(PaneFocus, Target),
    Active(PaneFocus, Lease),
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

    fn check_pane(
        &self,
        pane: &Target,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<(), focus::Lookup> {
        if cancel.is_cancelled() {
            return Err(focus::Lookup::Unanswered("recording stopped"));
        }
        let until = || {
            if cancel.is_cancelled() {
                Instant::now()
            } else {
                deadline
            }
        };
        self.check(&pane.client, until)?;
        let current = tmux::input_pane(&pane.client, &pane.socket, pane.server, deadline, cancel)?;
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
    pub(super) fn recording_cursor(&self) -> impl FnMut(bool, &CancelToken) -> bool + use<> {
        let mut cursor = match self {
            Self::Ghostty(_) => None,
            Self::Tmux(pane) => Some(pane.clone().into_cursor()),
        };
        move |in_front, cancel| {
            if cancel.is_cancelled() {
                return false;
            }
            let deadline = Instant::now() + CURSOR_BUDGET;
            if let Some(Cursor::Active(focus, lease)) = &mut cursor {
                let focused = in_front
                    && match focus.check_pane(&lease.target, deadline, cancel) {
                        Ok(()) => true,
                        Err(focus::Lookup::Elsewhere(_)) => false,
                        // A missed check can't confirm focus or rule it out.
                        Err(focus::Lookup::Unanswered(_)) => return !cancel.is_cancelled(),
                    };
                return lease.track(focused, deadline, cancel);
            }
            let Some(Cursor::Pending(focus, target)) = cursor.take() else {
                return false;
            };
            if !in_front || focus.check_pane(&target, deadline, cancel).is_err() {
                cursor = Some(Cursor::Pending(focus, target));
                return true;
            }
            cursor = target
                .acquire(deadline, cancel)
                .map(|lease| Cursor::Active(focus, lease));
            cursor.is_some()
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
    fn only_a_false_boolean_marks_paste_disabled() {
        assert!(is_disabled(cf::Boolean::value_false()));
        assert!(!is_disabled(cf::Boolean::value_true()));
        assert!(!is_disabled(&cf::Number::from_i64(0)));
        assert!(!is_disabled(cf::str!(c"false")));
    }
}
