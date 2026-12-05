//! Pasting into a terminal through its own paste path, so a program that
//! asked for bracketed paste reads the text as text.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;

use super::Undelivered;
use crate::delivery::DeliveryError;

mod focus;
mod ghostty;
mod key_window;
mod scripting;
mod tmux;

#[derive(Clone)]
pub(super) enum Paste {
    Ghostty(ghostty::Terminal),
    Tmux(tmux::Pane),
}

/// What a terminal that takes typed keys says of its focused tab.
pub(super) enum Tab {
    /// No terminal named a tab.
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

impl Paste {
    /// An error means typed keys. Keys go with no warning when there is no
    /// paste path, or no trusted tmux client in front. Any other refusal is
    /// warned about here.
    pub(super) fn focused(process: u32, bundle_id: &str) -> Result<Self, Tab> {
        let refused = |reason| {
            tracing::warn!(
                reason,
                "the terminal takes typed keys, which Vim modes may run as commands"
            );
        };
        if bundle_id == ghostty::BUNDLE_ID {
            return ghostty::Terminal::focused(process)
                .map(Self::Ghostty)
                .map_err(|reason| {
                    refused(reason);
                    Tab::Unnamed
                });
        }
        let Some(host) = tmux::Host::of(bundle_id) else {
            return Err(Tab::Unnamed);
        };
        tmux::Pane::focused(host, process)
            .map(Self::Tmux)
            .map_err(|unpinned| {
                if let tmux::Unpinned::PaneUnknown(reason) | tmux::Unpinned::Refused(reason) =
                    unpinned
                {
                    refused(reason);
                }
                Tab::from(unpinned)
            })
    }

    /// Whether the paste finds its exact place again, so text may wait even
    /// when the field can't be read. A Ghostty terminal can't: a multiplexer
    /// inside it may show another pane by then.
    pub(super) fn pins_target(&self) -> bool {
        matches!(self, Self::Tmux(_))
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
            Self::Tmux(pane) => pane.check_pin(process),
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
    fn a_tab_whose_tmux_pane_was_not_pinned_keeps_no_tty() {
        let unpinned = tmux::Unpinned::PaneUnknown("no tmux server lists the client");
        assert!(matches!(Tab::from(unpinned), Tab::UnpinnedPane));
        let shell = tmux::Unpinned::NoTmux {
            tty: "/dev/ttys004".to_owned(),
        };
        assert!(matches!(Tab::from(shell), Tab::Shell(tty) if tty == "/dev/ttys004"));
        let refused = tmux::Unpinned::Refused("focused tab unaddressable");
        assert!(matches!(Tab::from(refused), Tab::Unnamed));
    }
}
