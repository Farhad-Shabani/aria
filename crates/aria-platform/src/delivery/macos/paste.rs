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
                Ok(terminal) => Self::Paste(Paste::Ghostty(terminal)),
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
