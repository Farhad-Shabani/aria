//! Checks that keyboard focus is still where a route found it, and how long
//! one check may take.

use std::time::Duration;

use super::super::anchor;
use crate::delivery::DeliveryError;

/// The budget for one lookup: an Apple Event, a pass of Accessibility
/// reads, or a tmux query. A terminal answers on its main thread, so a busy
/// one must not hold a press.
pub(super) const LOOKUP_TIMEOUT: Duration = Duration::from_secs(1);

/// Why the focused place in a terminal is unknown.
pub(super) enum Lookup {
    /// Keyboard focus is somewhere text must not go, or Accessibility can't
    /// show where it is.
    Elsewhere(&'static str),
    /// The focused target refuses input, such as a tmux pane with input off.
    Refused(&'static str),
    /// The terminal or tmux didn't answer, or may no longer be driven.
    Unanswered(&'static str),
}

impl Lookup {
    pub(super) fn reason(&self) -> &'static str {
        match self {
            Self::Elsewhere(reason) | Self::Refused(reason) | Self::Unanswered(reason) => reason,
        }
    }
}

/// Focus somewhere else is a target change, so text may wait for the person
/// to come back. A refused or unanswered lookup stops the press.
pub(super) fn verdict<T: PartialEq>(
    pinned: &T,
    current: Result<T, Lookup>,
) -> Result<(), DeliveryError> {
    match current {
        Ok(place) if place == *pinned => Ok(()),
        Ok(_) => Err(anchor::target_changed("focus moved to another terminal")),
        Err(Lookup::Elsewhere(reason)) => Err(anchor::target_changed(reason)),
        Err(Lookup::Refused(reason) | Lookup::Unanswered(reason)) => {
            tracing::warn!(reason, "the terminal can't confirm its focus");
            Err(DeliveryError::TargetUnavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_elsewhere_waits_and_a_silent_terminal_stops_the_press() {
        assert!(verdict(&"A1".to_owned(), Ok("A1".into())).is_ok());
        assert!(matches!(
            verdict(&"A1".to_owned(), Ok("B2".into())),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            verdict(&"A1".to_owned(), Err(Lookup::Elsewhere("quick terminal"))),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            verdict(&"A1".to_owned(), Err(Lookup::Unanswered("timed out"))),
            Err(DeliveryError::TargetUnavailable)
        ));
        assert!(matches!(
            verdict(&"A1".to_owned(), Err(Lookup::Refused("input off"))),
            Err(DeliveryError::TargetUnavailable)
        ));
    }
}
