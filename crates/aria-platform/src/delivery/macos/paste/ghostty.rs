//! Text into Ghostty as a paste, through its scripting interface.
//!
//! Ghostty handles `input text` like Cmd-V, without the clipboard or its
//! paste confirmation.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use objc2::rc::Retained;
use objc2_foundation::{NSAppleEventDescriptor, NSString};

use super::super::{Undelivered, terminal, time_left, window};
use super::focus::{self, LOOKUP_TIMEOUT, Lookup};
use super::scripting::{self, DIRECT_OBJECT, code};
use super::{PaneFocus, PinnedTab, key_window, tmux};
use crate::delivery::DeliveryError;

pub(super) const BUNDLE_ID: &str = "com.mitchellh.ghostty";

// Ghostty.sdef.
const SUITE: u32 = code(b"Ghst");
const INPUT_TEXT: u32 = code(b"InTx");
const INPUT_TARGET: u32 = code(b"GItT");
const SEND_KEY: u32 = code(b"SKey");
const KEY_TARGET: u32 = code(b"GKeT");
const TERMINAL: u32 = code(b"Gtrm");
const FRONT_WINDOW: u32 = code(b"GFWn");
const SELECTED_TAB: u32 = code(b"GWsT");
const FOCUSED_TERMINAL: u32 = code(b"GTfT");
const UNIQUE_ID: u32 = code(b"ID  ");
const TTY: u32 = code(b"Gtty");

/// The Ghostty terminal surface a press started in, by the stable ID its
/// scripting interface gives.
#[derive(Clone)]
pub(in crate::delivery::macos) struct Terminal {
    id: String,
    /// Ghostty's front window as the press started, for scripting that
    /// names no tty.
    window: Option<cidre::cg::WindowId>,
}

impl Terminal {
    #[cfg(test)]
    pub(in crate::delivery::macos) fn for_test() -> Self {
        Self {
            id: "surface".into(),
            window: None,
        }
    }

    pub(super) fn focused(process: u32) -> Result<Self, &'static str> {
        let target = scripting::target(process)?;
        scripting::permit(&target, process, (SUITE, INPUT_TEXT))?;
        confirmed_id(&target, process, || Instant::now() + LOOKUP_TIMEOUT)
            .map(|id| Self {
                id,
                window: window::front_window(process),
            })
            .map_err(|lookup| lookup.reason())
    }

    /// Refuses unless keyboard focus is still in this terminal. Another tab
    /// of the same window counts as elsewhere.
    pub(super) fn check_pin(&self, process: u32) -> Result<(), DeliveryError> {
        let current = scripting::target(process)
            .map_err(Lookup::Unanswered)
            .and_then(|target| confirmed_id(&target, process, || Instant::now() + LOOKUP_TIMEOUT));
        focus::verdict(&self.id, current)
    }

    pub(super) fn check_focus(
        &self,
        process: u32,
        budget: Duration,
        cancel: &CancelToken,
    ) -> Result<(), Lookup> {
        if cancel.is_cancelled() {
            return Err(Lookup::Unanswered("recording stopped"));
        }
        let until = || {
            if cancel.is_cancelled() {
                Instant::now()
            } else {
                Instant::now() + budget
            }
        };
        let target = scripting::target(process).map_err(Lookup::Unanswered)?;
        let current = confirmed_id(&target, process, until)?;
        if current != self.id {
            return Err(Lookup::Elsewhere("focus moved to another terminal"));
        }
        Ok(())
    }

    pub(super) fn paste(
        &self,
        process: u32,
        text: &str,
        timeout: Duration,
    ) -> Result<(), Undelivered> {
        let refused = || Undelivered::Refused(DeliveryError::TargetUnavailable);
        let target = scripting::target(process).map_err(|_| refused())?;
        let terminal = self.specifier().ok_or_else(refused)?;
        let event = scripting::event(SUITE, INPUT_TEXT, &target);
        event.setParamDescriptor_forKeyword(
            &NSAppleEventDescriptor::descriptorWithString(&NSString::from_str(text)),
            DIRECT_OBJECT,
        );
        event.setParamDescriptor_forKeyword(&terminal, INPUT_TARGET);
        scripting::send(&event, timeout)
            .map(drop)
            .map_err(scripting::sent_error)
    }

    /// Reaches this terminal even after focus moves to another.
    pub(in crate::delivery::macos) fn press_backspace(
        &self,
        process: u32,
        timeout: Duration,
    ) -> Result<(), &'static str> {
        let target = scripting::target(process)?;
        let terminal = self.specifier().ok_or("terminal unaddressable")?;
        let event = scripting::event(SUITE, SEND_KEY, &target);
        event.setParamDescriptor_forKeyword(
            &NSAppleEventDescriptor::descriptorWithString(&NSString::from_str("backspace")),
            DIRECT_OBJECT,
        );
        event.setParamDescriptor_forKeyword(&terminal, KEY_TARGET);
        scripting::send(&event, timeout)
            .map(drop)
            .map_err(|_| "Ghostty did not take the backspace")
    }

    // Delivery pins no pane here, so tmux inside answers with the pane active
    // now, which may not be the one the press started in.
    pub(super) fn working_folder(
        &self,
        process: u32,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<PathBuf, &'static str> {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        let tty = || self.tty(process, time_left(deadline)?);
        let focused = || {
            let target = scripting::target(process).ok()?;
            confirmed_id(&target, process, || deadline).ok()
        };
        tty_or_window(
            tty,
            &self.id,
            focused,
            |tty| terminal::shell_folder(tty, deadline, cancel),
            || {
                let pinned = self.window.ok_or("no Ghostty window was in front")?;
                window::working_folder(process, pinned, deadline, cancel)
            },
        )
    }

    fn tty(&self, process: u32, timeout: Duration) -> Result<String, &'static str> {
        let target = scripting::target(process)?;
        let tty = self
            .specifier()
            .and_then(|terminal| scripting::property(TTY, &terminal))
            .ok_or("terminal unaddressable")?;
        scripting::get_text(&target, &tty, timeout).map_err(|lookup| lookup.reason())
    }

    pub(super) fn pane(&self, process: u32, deadline: Instant) -> Option<tmux::Pane> {
        let tty = self.tty(process, time_left(deadline).ok()?).ok()?;
        let focus = PaneFocus {
            process,
            tty,
            tab: PinnedTab::Ghostty(self.id.clone()),
        };
        tmux::Pane::pin(focus, deadline)
            .inspect_err(|reason| {
                if let tmux::Unpinned::PaneUnknown(reason) = reason {
                    tracing::debug!(reason, "no pinned Ghostty pane");
                }
            })
            .ok()
    }

    fn specifier(&self) -> Option<Retained<NSAppleEventDescriptor>> {
        scripting::specifier(
            TERMINAL,
            UNIQUE_ID,
            &NSAppleEventDescriptor::descriptorWithString(&NSString::from_str(&self.id)),
            &NSAppleEventDescriptor::nullDescriptor(),
        )
    }
}

// A terminal whose scripting names no tty is read through its window's
// document, but only while it has the window's focus. The document belongs
// to the window, which may show another split or tab, or the terminal that
// replaced a closed one. The tty and the focus are each checked again after
// the read. A terminal that closed and gave its tty to another, or a switch
// to another split, can't pass.
fn tty_or_window(
    mut tty: impl FnMut() -> Result<String, &'static str>,
    pinned: &str,
    mut focused: impl FnMut() -> Option<String>,
    shell_folder: impl FnOnce(&str) -> Result<PathBuf, &'static str>,
    window_folder: impl FnOnce() -> Result<PathBuf, &'static str>,
) -> Result<PathBuf, &'static str> {
    let lost = Err("the press's terminal no longer has the window's focus");
    if let Ok(first) = tty() {
        let folder = shell_folder(&first)?;
        if tty()? != first {
            return Err("the terminal's tty went to another terminal");
        }
        return Ok(folder);
    }
    if focused().as_deref() != Some(pinned) {
        return lost;
    }
    let folder = window_folder()?;
    if focused().as_deref() != Some(pinned) {
        return lost;
    }
    Ok(folder)
}

/// Each step asks `deadline` for its end. A fresh one per step gives the
/// key-window check its full time after a slow scripting answer.
pub(super) fn confirmed_id(
    target: &NSAppleEventDescriptor,
    process: u32,
    deadline: impl Fn() -> Instant,
) -> Result<String, Lookup> {
    let app = NSAppleEventDescriptor::nullDescriptor();
    let terminal = scripting::property(FRONT_WINDOW, &app)
        .and_then(|window| scripting::property(SELECTED_TAB, &window))
        .and_then(|tab| scripting::property(FOCUSED_TERMINAL, &tab))
        .and_then(|terminal| scripting::property(UNIQUE_ID, &terminal))
        .ok_or(Lookup::Unanswered("focused terminal unaddressable"))?;
    let timeout = time_left(deadline()).map_err(Lookup::Unanswered)?;
    let id = scripting::get_text(target, &terminal, timeout)?;
    key_window::confirm(process, deadline())?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::macos::{Paste, Route, Surface};
    use crate::delivery::{CaretUpdate, CaretWatch, TargetFocus};

    #[test]
    fn a_surface_without_a_recording_cursor_can_still_watch_focus() {
        let terminal = Paste::Ghostty(Terminal::for_test());
        let mut sample = terminal.recording_cursor(u32::MAX, Default::default(), Surface::Ghostty);
        let cancel = CancelToken::new();
        let recording = sample(
            &|| panic!("no focus check requested"),
            &cancel,
            CaretWatch::RecordingOnly,
        )
        .unwrap();
        assert!(matches!(recording.caret, CaretUpdate::Unavailable));
        let behind = sample(&|| false, &cancel, CaretWatch::FocusOnly).unwrap();
        assert_eq!(behind.focus, TargetFocus::Unknown);
    }

    #[test]
    fn ghostty_neither_splits_nor_resumes_a_paste_in_an_unpinned_pane() {
        let route = Route::Paste(Paste::Ghostty(Terminal {
            id: "split".into(),
            window: None,
        }));

        assert_eq!(route.paces(), None);
        assert!(!route.lets_text_wait());
    }

    #[test]
    fn only_the_focused_terminal_without_a_tty_reads_its_window() {
        let shell = |_: &str| Ok(PathBuf::from("/Users/a/shell"));
        let window = || Ok(PathBuf::from("/Users/a/window"));
        let no_tty = || Err("the terminal named no tty");
        let a_tty = || Ok("/dev/ttys004".to_owned());
        let lost = Err("the press's terminal no longer has the window's focus");

        assert_eq!(
            tty_or_window(a_tty, "A", || None, shell, window),
            Ok(PathBuf::from("/Users/a/shell"))
        );
        assert_eq!(
            tty_or_window(no_tty, "A", || Some("A".into()), shell, window),
            Ok(PathBuf::from("/Users/a/window"))
        );
        assert_eq!(
            tty_or_window(no_tty, "A", || Some("B".into()), shell, window),
            lost
        );
        assert_eq!(tty_or_window(no_tty, "A", || None, shell, window), lost);
        let mut answers = ["A", "B"].into_iter();
        assert_eq!(
            tty_or_window(
                no_tty,
                "A",
                || answers.next().map(String::from),
                shell,
                window
            ),
            lost
        );
    }

    #[test]
    fn a_tty_that_went_to_another_terminal_during_the_read_gives_no_folder() {
        let shell = |_: &str| Ok(PathBuf::from("/Users/a/elsewhere"));
        let window = || Ok(PathBuf::from("/Users/a/window"));
        let mut ttys = ["/dev/ttys004", "/dev/ttys007"].into_iter();

        let folder = tty_or_window(
            || Ok(ttys.next().unwrap().to_owned()),
            "A",
            || Some("A".into()),
            shell,
            window,
        );

        assert_eq!(folder, Err("the terminal's tty went to another terminal"));
    }
}
