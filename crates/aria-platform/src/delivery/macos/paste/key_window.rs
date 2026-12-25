//! Whether a terminal's key window is where text may go.
//!
//! A terminal's scripting interface names its front window's focused tab.
//! That misses panels, such as Ghostty's quick terminal, and windows that
//! aren't terminals. So Accessibility must confirm that window has keyboard
//! focus first.

use std::time::Instant;

use cidre::ax;

use super::super::element;
use super::focus::Lookup;

pub(super) fn confirm(process: u32, deadline: Instant) -> Result<(), Lookup> {
    is_front_terminal(&key_window(process, deadline)?)
}

struct KeyWindow {
    standard: bool,
    frontmost: bool,
    terminal_focused: bool,
}

/// Titles can't identify a window: a quick terminal can share its front
/// window's title.
fn is_front_terminal(key: &KeyWindow) -> Result<(), Lookup> {
    if !key.standard {
        return Err(Lookup::Elsewhere(
            "the key window is a panel, such as Ghostty's quick terminal",
        ));
    }
    if !key.frontmost {
        return Err(Lookup::Elsewhere(
            "another window is in front of the key window",
        ));
    }
    if !key.terminal_focused {
        return Err(Lookup::Elsewhere("the key window is not a terminal"));
    }
    Ok(())
}

fn key_window(process: u32, deadline: Instant) -> Result<KeyWindow, Lookup> {
    let pid = i32::try_from(process).map_err(|_| Lookup::Unanswered("process id out of range"))?;
    let app = ax::UiElement::with_app_pid(pid);
    element::limit(&app, deadline).map_err(Lookup::Unanswered)?;
    let window = app
        .attr_value(ax::attr::focused_window())
        .map_err(|error| {
            if element::is_absent(error) {
                Lookup::Elsewhere("no key window")
            } else {
                Lookup::Unanswered("key window unreadable")
            }
        })?;
    let frontmost =
        element::is_first_window(&app, &window, deadline).map_err(Lookup::Unanswered)?;
    let window =
        element::ui_element(&window).ok_or(Lookup::Unanswered("key window is not an element"))?;
    element::limit(window, deadline).map_err(Lookup::Unanswered)?;
    let standard = window
        .attr_value(ax::attr::subrole())
        .is_ok_and(|subrole| subrole.equal(ax::sub_role::standard_window()));
    let field = element::focus_of(&app, deadline)
        .map_err(Lookup::Unanswered)?
        .ok_or(Lookup::Elsewhere("no focused element"))?;
    element::limit(&field, deadline).map_err(Lookup::Unanswered)?;
    let terminal_focused = field
        .role()
        .is_ok_and(|role| role.equal(ax::role::text_area()));
    Ok(KeyWindow {
        standard,
        frontmost,
        terminal_focused,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRONT_TERMINAL: KeyWindow = KeyWindow {
        standard: true,
        frontmost: true,
        terminal_focused: true,
    };

    #[test]
    fn text_goes_to_a_terminal_only_when_its_key_window_is_the_front_terminal_window() {
        assert!(is_front_terminal(&FRONT_TERMINAL).is_ok());
        let quick_terminal = KeyWindow {
            standard: false,
            ..FRONT_TERMINAL
        };
        let behind_a_floating_window = KeyWindow {
            frontmost: false,
            ..FRONT_TERMINAL
        };
        let about_window = KeyWindow {
            terminal_focused: false,
            ..FRONT_TERMINAL
        };
        for key in [quick_terminal, behind_a_floating_window, about_window] {
            assert!(matches!(is_front_terminal(&key), Err(Lookup::Elsewhere(_))));
        }
        assert!(matches!(
            confirm(std::process::id(), Instant::now()),
            Err(Lookup::Unanswered(_))
        ));
    }
}
