//! Text into a tmux pane as a paste, for terminals that can't paste from a
//! script.
//!
//! The terminal names its focused tab's tty, and the tmux client in front on
//! that tty names the pane. `paste-buffer -p` adds paste markers only if the
//! pane asked for them.

use std::path::PathBuf;
use std::process::Output;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_primitives::process::RunError;
use objc2_foundation::NSAppleEventDescriptor;

use super::super::Undelivered;
use super::super::terminal::{
    Client, is_private_socket, pane_of, proc_info, run_tmux, terminal_device,
};
use super::focus::{self, LOOKUP_TIMEOUT, Lookup};
use super::key_window;
use super::scripting::{self, CORE_SUITE, GET_DATA, code};
use crate::delivery::DeliveryError;

/// A terminal that can name its focused tab's tty but can't paste from a
/// script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Host {
    Terminal,
    ITerm,
}

impl Host {
    pub(super) fn of(bundle_id: &str) -> Option<Self> {
        match bundle_id {
            "com.apple.Terminal" => Some(Self::Terminal),
            "com.googlecode.iterm2" => Some(Self::ITerm),
            _ => None,
        }
    }

    /// Terminal.sdef: `tty of selected tab of window 1`.
    /// iTerm2.sdef: `tty of current session of current window`.
    fn tty(self) -> Option<objc2::rc::Retained<NSAppleEventDescriptor>> {
        let app = NSAppleEventDescriptor::nullDescriptor();
        match self {
            Self::Terminal => scripting::element_at(code(b"cwin"), 1, &app)
                .and_then(|window| scripting::property(code(b"tcnt"), &window))
                .and_then(|tab| scripting::property(code(b"ttty"), &tab)),
            Self::ITerm => scripting::property(code(b"Crwn"), &app)
                .and_then(|window| scripting::property(code(b"Wcsn"), &window))
                .and_then(|session| scripting::property(code(b"Stty"), &session)),
        }
    }
}

/// Why a press can't paste through tmux.
pub(super) enum Unpinned {
    /// No trusted tmux client is in front on the focused tab.
    NoTmux {
        tty: String,
    },
    /// A trusted tmux client is in front on the focused tab, but which pane
    /// it shows is unknown.
    PaneUnknown(&'static str),
    Refused(&'static str),
}

/// The tmux pane a press started in, through the client in front on the
/// focused tab.
#[derive(Clone)]
pub(in crate::delivery::macos) struct Pane {
    host: Host,
    client: Client,
    socket: PathBuf,
    server: i32,
    place: Place,
}

/// What must stay the same for text to keep going to the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    tty: String,
    pane: String,
}

impl Pane {
    pub(super) fn focused(host: Host, process: u32) -> Result<Self, Unpinned> {
        let target = scripting::target(process).map_err(Unpinned::Refused)?;
        scripting::permit(&target, process, (CORE_SUITE, GET_DATA)).map_err(Unpinned::Refused)?;
        let tty = confirmed_tty(host, &target, process)
            .map_err(|lookup| Unpinned::Refused(lookup.reason()))?;
        let Some(client) = Client::in_front(&tty) else {
            return Err(Unpinned::NoTmux { tty });
        };
        let (socket, server, shown) = client
            .server(|| Ok(LOOKUP_TIMEOUT), &CancelToken::new())
            .map_err(Unpinned::PaneUnknown)?;
        Ok(Self {
            host,
            client,
            socket,
            server,
            place: Place {
                tty,
                pane: shown.pane,
            },
        })
    }

    /// Refuses unless the same tab has focus, its client is still in front,
    /// and that client shows the same pane, ready for input.
    pub(super) fn check_pin(&self, process: u32) -> Result<(), DeliveryError> {
        let current = scripting::target(process)
            .map_err(Lookup::Unanswered)
            .and_then(|target| confirmed_tty(self.host, &target, process))
            .and_then(|tty| {
                if !self.client.is_in_front(&tty) {
                    return Err(Lookup::Elsewhere(
                        "the tmux client isn't in front on the focused tab",
                    ));
                }
                if !is_private_socket(&self.socket, rustix::process::getuid().as_raw()) {
                    return Err(Lookup::Unanswered("the tmux socket is no longer private"));
                }
                let listing = self
                    .client
                    .look(&self.socket, LOOKUP_TIMEOUT, &CancelToken::new())
                    .ok_or(Lookup::Unanswered("tmux did not answer"))?;
                let shown = pane_of(&listing, self.client.pid)
                    .ok_or(Lookup::Elsewhere("the tmux client detached"))?
                    .map_err(Lookup::Elsewhere)?;
                // tmux skips a paste into a pane with input off, and still
                // succeeds.
                if shown.input_off {
                    return Err(Lookup::Unanswered("the tmux pane takes no input"));
                }
                // Keys go to the mode, so the person isn't typing into the
                // pane's program.
                if shown.in_mode {
                    return Err(Lookup::Elsewhere(
                        "the tmux pane is in a mode, such as copy mode",
                    ));
                }
                let child_terminals = proc_info::children(self.server)
                    .into_iter()
                    .filter_map(proc_info::terminal);
                if has_popup(&listing, child_terminals) {
                    return Err(Lookup::Elsewhere("a tmux popup is open"));
                }
                Ok(Place {
                    tty,
                    pane: shown.pane,
                })
            });
        focus::verdict(&self.place, current)
    }

    pub(super) fn working_folder(
        &self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<PathBuf, &'static str> {
        self.client.pane_folder(
            &self.socket,
            self.server,
            &self.place.pane,
            deadline,
            cancel,
        )
    }

    pub(super) fn paste(&self, text: &str, timeout: Duration) -> Result<(), Undelivered> {
        let buffer = buffer_name();
        let pasted = run_tmux(
            &self.client.tmux,
            &self.socket,
            &[
                "load-buffer",
                "-b",
                &buffer,
                "-",
                ";",
                "paste-buffer",
                "-p",
                "-d",
                "-b",
                &buffer,
                "-t",
                &self.place.pane,
            ],
            text.as_bytes(),
            timeout,
            &CancelToken::new(),
        );
        let outcome = paste_outcome(pasted);
        if outcome.is_err() {
            self.delete_buffer(&buffer);
        }
        outcome
    }

    /// A paste that failed after `load-buffer` leaves the text in the buffer.
    fn delete_buffer(&self, buffer: &str) {
        let deleted = run_tmux(
            &self.client.tmux,
            &self.socket,
            &["delete-buffer", "-b", buffer],
            &[],
            LOOKUP_TIMEOUT,
            &CancelToken::new(),
        );
        if !deleted.is_ok_and(|output| output.status.success()) {
            tracing::debug!("tmux kept no paste buffer to delete, or didn't answer");
        }
    }
}

/// A random name, so a paste neither replaces nor deletes one of the person's
/// buffers.
fn buffer_name() -> String {
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("aria-{random:016x}")
}

/// tmux stops a command list at its first error, so an exit with an error
/// means `paste-buffer` wrote nothing. Once tmux has started, any other
/// failure, a signal among them, may come after the paste landed.
fn paste_outcome(pasted: Result<Output, RunError>) -> Result<(), Undelivered> {
    match pasted {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) if output.status.code().is_some() => {
            tracing::warn!(status = %output.status, "tmux refused the text");
            Err(Undelivered::Refused(DeliveryError::TargetUnavailable))
        }
        Err(RunError::Spawn(error)) => {
            tracing::warn!(%error, "tmux couldn't start");
            Err(Undelivered::Refused(DeliveryError::TargetUnavailable))
        }
        Ok(output) => {
            tracing::warn!(status = %output.status, "tmux didn't confirm the paste");
            Err(Undelivered::Uncertain(DeliveryError::PasteUnconfirmed))
        }
        Err(error) => {
            tracing::warn!(%error, "tmux didn't confirm the paste");
            Err(Undelivered::Uncertain(DeliveryError::PasteUnconfirmed))
        }
    }
}

fn confirmed_tty(
    host: Host,
    target: &NSAppleEventDescriptor,
    process: u32,
) -> Result<String, Lookup> {
    let tty = host
        .tty()
        .ok_or(Lookup::Unanswered("focused tab unaddressable"))?;
    let tty = scripting::get_text(target, &tty, LOOKUP_TIMEOUT)?;
    key_window::confirm(process, Instant::now() + LOOKUP_TIMEOUT).map_err(Lookup::Elsewhere)?;
    Ok(tty)
}

/// Whether a child of the tmux server runs on a terminal no pane has, as a
/// popup's program does. tmux keeps typed keys from the pane under a popup,
/// but not a paste. tmux shows no format for a popup, a menu or its command
/// prompt, nor which client a popup belongs to. So a popup whose program
/// exited goes unseen, and another client's popup counts too.
fn has_popup(listing: &str, child_terminals: impl IntoIterator<Item = u32>) -> bool {
    let panes: Vec<u32> = listing
        .lines()
        .filter_map(|line| line.strip_prefix("tty "))
        .filter_map(terminal_device)
        .collect();
    child_terminals
        .into_iter()
        .any(|device| !panes.contains(&device))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_server_child_on_a_terminal_no_pane_has_is_a_popup() {
        let pane = terminal_device("/dev/null").expect("a device");
        let listing = "92 0 0 attached %17 0 0\ntty /dev/null\n";

        assert!(!has_popup(listing, [pane]));
        assert!(has_popup(listing, [pane, pane + 1]));
        assert!(!has_popup(listing, []));
    }

    #[test]
    fn only_a_tmux_that_never_started_or_answered_with_an_error_took_no_text() {
        use std::os::unix::process::ExitStatusExt;

        let exited = |code: i32| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        let failure = || std::io::Error::other("broken pipe");

        assert!(paste_outcome(Ok(exited(0))).is_ok());
        let killed = Output {
            status: std::process::ExitStatus::from_raw(9),
            ..exited(0)
        };
        assert!(matches!(
            paste_outcome(Ok(killed)),
            Err(Undelivered::Uncertain(DeliveryError::PasteUnconfirmed))
        ));
        assert!(matches!(
            paste_outcome(Ok(exited(1))),
            Err(Undelivered::Refused(_))
        ));
        assert!(matches!(
            paste_outcome(Err(RunError::Spawn(failure()))),
            Err(Undelivered::Refused(_))
        ));
        for error in [
            RunError::Write(failure()),
            RunError::Read(failure()),
            RunError::TimedOut(Duration::from_secs(1)),
        ] {
            assert!(matches!(
                paste_outcome(Err(error)),
                Err(Undelivered::Uncertain(DeliveryError::PasteUnconfirmed))
            ));
        }
    }

    #[test]
    fn only_the_two_terminals_without_a_paste_command_go_through_tmux() {
        assert_eq!(Host::of("com.apple.Terminal"), Some(Host::Terminal));
        assert_eq!(Host::of("com.googlecode.iterm2"), Some(Host::ITerm));
        assert_eq!(Host::of("com.mitchellh.ghostty"), None);
    }
}
