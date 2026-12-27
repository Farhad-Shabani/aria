//! The terminal names its focused tab's tty, and the tmux client in front on
//! that tty names the pane. `paste-buffer -p` adds paste markers only if the
//! pane asked for them.

use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_primitives::process::RunError;
use objc2_foundation::NSAppleEventDescriptor;

use super::super::terminal::{
    Client, cursor::Target, is_private_socket, pane_of, proc_info, run_tmux, terminal_device,
};
use super::super::{Undelivered, time_left};
use super::focus::{self, LOOKUP_TIMEOUT, Lookup};
use super::scripting::{self, CORE_SUITE, GET_DATA, code};
use super::{BackspaceError, PaneFocus, PinnedTab, key_window};
use crate::delivery::DeliveryError;
use crate::process::children;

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
    focus: PaneFocus,
    client: Client,
    socket: PathBuf,
    server: i32,
    pane: String,
    initially_blocked: bool,
}

impl Pane {
    #[cfg(test)]
    pub(in crate::delivery::macos) fn for_test(
        tmux: PathBuf,
        socket: PathBuf,
        server: i32,
        pane: String,
        client_pid: i32,
    ) -> Self {
        Self {
            focus: PaneFocus {
                process: std::process::id(),
                tty: String::new(),
                tab: PinnedTab::Ghostty("test".into()),
            },
            client: Client {
                pid: client_pid,
                tmux,
            },
            socket,
            server,
            pane,
            initially_blocked: false,
        }
    }

    #[cfg(test)]
    pub(in crate::delivery::macos) fn with_initially_blocked(mut self, blocked: bool) -> Self {
        self.initially_blocked = blocked;
        self
    }

    pub(super) fn focused(host: Host, process: u32) -> Result<Self, Unpinned> {
        let target = scripting::target(process).map_err(Unpinned::Refused)?;
        scripting::permit(&target, process, (CORE_SUITE, GET_DATA)).map_err(Unpinned::Refused)?;
        let tty = confirmed_tty(host, &target, process, || Instant::now() + LOOKUP_TIMEOUT)
            .map_err(|lookup| Unpinned::Refused(lookup.reason()))?;
        Self::pin(
            PaneFocus {
                process,
                tty,
                tab: PinnedTab::Tmux(host),
            },
            Instant::now() + LOOKUP_TIMEOUT,
        )
    }

    pub(super) fn pin(focus: PaneFocus, deadline: Instant) -> Result<Self, Unpinned> {
        let Some(client) = Client::in_front(&focus.tty) else {
            return Err(Unpinned::NoTmux { tty: focus.tty });
        };
        let (socket, server, shown, listing) = client
            .server(|| time_left(deadline), &CancelToken::never())
            .map_err(Unpinned::PaneUnknown)?;
        let child_terminals = std::iter::once_with(|| children(server))
            .flatten()
            .filter_map(proc_info::terminal);
        Ok(Self {
            focus,
            client,
            socket,
            server,
            pane: shown.pane,
            initially_blocked: shown.in_mode
                || shown.input_off
                || has_popup(&listing, child_terminals),
        })
    }

    pub(in crate::delivery::macos) fn is_ghostty(&self) -> bool {
        matches!(self.focus.tab, PinnedTab::Ghostty(_))
    }

    pub(in crate::delivery::macos) fn server(&self) -> i32 {
        self.server
    }

    pub(in crate::delivery::macos) fn pane_id(&self) -> &str {
        &self.pane
    }

    pub(in crate::delivery::macos) fn initially_blocked(&self) -> bool {
        self.initially_blocked
    }

    pub(in crate::delivery::macos) fn check_pin(&self) -> Result<(), DeliveryError> {
        self.check_pin_with_cancel(&CancelToken::never())
    }

    pub(in crate::delivery::macos) fn check_pin_with_cancel(
        &self,
        cancel: &CancelToken,
    ) -> Result<(), DeliveryError> {
        let current = self.focus.check(&self.client, || {
            if cancel.is_cancelled() {
                Instant::now()
            } else {
                Instant::now() + LOOKUP_TIMEOUT
            }
        });
        let pane = current.and_then(|()| {
            input_pane(
                &self.client,
                &self.socket,
                self.server,
                Instant::now() + LOOKUP_TIMEOUT,
                cancel,
            )
        });
        focus::verdict(&self.pane, pane)
    }

    pub(in crate::delivery::macos) fn capture_header(
        &self,
        format: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, &'static str> {
        self.capture_args(
            &["display-message", "-p", "-t", &self.pane, format],
            timeout,
            cancel,
        )
    }

    pub(in crate::delivery::macos) fn capture_line(
        &self,
        format: &str,
        line: usize,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, &'static str> {
        let row = line.to_string();
        self.capture_args(
            &[
                "display-message",
                "-p",
                "-t",
                &self.pane,
                format,
                ";",
                "capture-pane",
                "-p",
                "-N",
                "-S",
                &row,
                "-E",
                &row,
                "-t",
                &self.pane,
            ],
            timeout,
            cancel,
        )
    }

    pub(in crate::delivery::macos) fn capture(
        &self,
        format: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, &'static str> {
        self.capture_args(
            &[
                "display-message",
                "-p",
                "-t",
                &self.pane,
                format,
                ";",
                "capture-pane",
                "-p",
                "-N",
                "-t",
                &self.pane,
            ],
            timeout,
            cancel,
        )
    }

    fn capture_args(
        &self,
        args: &[&str],
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String, &'static str> {
        if cancel.is_cancelled() {
            return Err("tmux undo cancelled");
        }
        if !is_private_socket(&self.socket, rustix::process::getuid().as_raw()) {
            return Err("the tmux socket is no longer private");
        }
        let output = run_tmux(&self.client.tmux, &self.socket, args, &[], timeout, cancel)
            .map_err(|_| "tmux did not answer")?;
        if !output.status.success() {
            return Err("tmux refused to capture the pane");
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub(in crate::delivery::macos) fn send_backspaces(
        &self,
        guard: &str,
        count: usize,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(), BackspaceError> {
        if count == 0 {
            return Ok(());
        }
        if cancel.is_cancelled() {
            return Err(BackspaceError::Refused("tmux undo cancelled"));
        }
        if !is_private_socket(&self.socket, rustix::process::getuid().as_raw()) {
            return Err(BackspaceError::Refused(
                "the tmux socket is no longer private",
            ));
        }
        let pane = &self.pane;
        let command = format!("send-keys -N {count} -t {pane} BSpace");
        let output = run_tmux(
            &self.client.tmux,
            &self.socket,
            &[
                "if-shell",
                "-F",
                "-t",
                pane,
                guard,
                &command,
                "display-message -p moved",
            ],
            &[],
            timeout,
            cancel,
        )
        .map_err(|error| match error {
            RunError::Spawn(_) => BackspaceError::Refused("tmux did not answer"),
            _ => BackspaceError::Unconfirmed("tmux did not answer"),
        })?;
        if !output.status.success() {
            return Err(BackspaceError::Unconfirmed("tmux refused backspace"));
        }
        if output.stdout == b"moved\n" {
            return Err(BackspaceError::Refused(
                "tmux pane changed before backspace",
            ));
        }
        Ok(())
    }

    pub(super) fn working_folder(
        &self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<PathBuf, &'static str> {
        self.client
            .pane_folder(&self.socket, self.server, &self.pane, deadline, cancel)
    }

    pub(super) fn into_cursor(self) -> super::TmuxCursor {
        let target = Target {
            client: self.client,
            socket: self.socket,
            server: self.server,
            pane: self.pane,
        };
        super::TmuxCursor::new(self.focus, target)
    }

    pub(in crate::delivery::macos) fn paste(
        &self,
        text: &str,
        timeout: Duration,
    ) -> Result<(), Undelivered> {
        let buffer = buffer_name();
        // tmux can switch panes while reading stdin. Recheck after the read.
        let pane = &self.pane;
        let guard = format!(
            "#{{==:#{{pid}}|#{{pane_id}}|#{{pane_active}}|#{{window_active}}|\
             #{{pane_in_mode}}|#{{pane_input_off}}|#{{pane_dead}},{}|{pane}|1|1|0|0|0}}",
            self.server
        );
        let command = format!(
            "load-buffer -b {buffer} - ; if-shell -F -t {pane} '{guard}' \
             {{ paste-buffer -p -d -b {buffer} -t {pane} }} \
             {{ delete-buffer -b {buffer} ; display-message -p moved }}"
        );
        let pasted = run_tmux(
            &self.client.tmux,
            &self.socket,
            &[
                "if-shell",
                "-F",
                "-t",
                pane,
                &guard,
                &command,
                "display-message -p moved",
            ],
            text.as_bytes(),
            timeout,
            &CancelToken::new(),
        );
        if matches!(&pasted, Ok(output) if output.status.success() && output.stdout == b"moved\n") {
            return Err(Undelivered::Refused(DeliveryError::TargetChanged));
        }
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

pub(super) fn input_pane(
    client: &Client,
    socket: &Path,
    server: i32,
    deadline: Instant,
    cancel: &CancelToken,
) -> Result<String, Lookup> {
    if !is_private_socket(socket, rustix::process::getuid().as_raw()) {
        return Err(Lookup::Unanswered("the tmux socket is no longer private"));
    }
    let timeout = time_left(deadline).map_err(Lookup::Unanswered)?;
    let listing = client
        .look(socket, timeout, cancel)
        .ok_or(Lookup::Unanswered("tmux did not answer"))?;
    let child_terminals = std::iter::once_with(|| children(server))
        .flatten()
        .filter_map(proc_info::terminal);
    eligible_pane(&listing, client.pid, child_terminals)
}

fn eligible_pane(
    listing: &str,
    client: i32,
    child_terminals: impl IntoIterator<Item = u32>,
) -> Result<String, Lookup> {
    let shown = pane_of(listing, client)
        .ok_or(Lookup::Elsewhere("the tmux client detached"))?
        .map_err(Lookup::Elsewhere)?;
    // tmux skips a paste into a pane with input off, and still succeeds.
    if shown.input_off {
        return Err(Lookup::Refused("the tmux pane takes no input"));
    }
    if shown.in_mode {
        return Err(Lookup::Elsewhere(
            "the tmux pane is in a mode, such as copy mode",
        ));
    }
    if has_popup(listing, child_terminals) {
        return Err(Lookup::Elsewhere("a tmux popup is open"));
    }
    Ok(shown.pane)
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

pub(super) fn confirmed_tty(
    host: Host,
    target: &NSAppleEventDescriptor,
    process: u32,
    deadline: impl Fn() -> Instant,
) -> Result<String, Lookup> {
    let tty = host
        .tty()
        .ok_or(Lookup::Unanswered("focused tab unaddressable"))?;
    let timeout = time_left(deadline()).map_err(Lookup::Unanswered)?;
    let tty = scripting::get_text(target, &tty, timeout)?;
    key_window::confirm(process, deadline())?;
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
    use std::process::{Command, Stdio};

    use aria_primitives::process::ChildProcess;

    use super::*;
    use crate::delivery::macos::{Input, Route, Surface, terminal::TestServer};

    #[test]
    fn missing_initial_terminal_focus_keeps_the_pinned_pane_eligible() {
        let mut pane = Pane::for_test(PathBuf::new(), PathBuf::new(), 1, "%0".into(), 2);
        pane.focus.process = u32::MAX;
        let mut refresh = super::super::Paste::Tmux(pane).recording_cursor(
            u32::MAX,
            Default::default(),
            Surface::Paste,
        );
        let cancel = CancelToken::new();
        let sample = refresh(
            &|| true,
            &cancel,
            crate::delivery::CaretWatch::RecordingAndFocus,
        )
        .expect("recording cursor stays active");
        assert!(matches!(sample.caret, crate::delivery::CaretUpdate::Native));
        assert_eq!(sample.focus, crate::delivery::TargetFocus::Unknown);
        let behind = refresh(
            &|| false,
            &cancel,
            crate::delivery::CaretWatch::RecordingAndFocus,
        )
        .expect("recording cursor stays active while behind");
        assert!(matches!(behind.caret, crate::delivery::CaretUpdate::Native));
        assert_eq!(behind.focus, crate::delivery::TargetFocus::Unknown);
        cancel.cancel();
        assert!(
            refresh(
                &|| true,
                &cancel,
                crate::delivery::CaretWatch::RecordingAndFocus
            )
            .is_none()
        );
    }

    #[test]
    #[ignore = "requires tmux and a pseudo-terminal"]
    fn ghostty_letters_never_follow_a_pane_switch() {
        let test = TestServer::start();
        let mut command = Command::new("/usr/bin/script");
        command
            .env_clear()
            .env("TERM", "xterm-256color")
            .args(["-q", "/dev/null"])
            .arg(&test.tmux)
            .arg("-S")
            .arg(&test.socket)
            .args(["attach-session", ";", "wait-for", "-S", "attached"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _client = ChildProcess::spawn(&mut command).unwrap();
        test.run(&["wait-for", "attached"]);
        let tty = test.run(&["list-clients", "-F", "#{client_tty}"]);
        let tty = tty.trim().to_owned();
        let mut pane = Pane {
            client: Client::in_front(&tty).expect("attached tmux"),
            focus: PaneFocus {
                process: std::process::id(),
                tab: PinnedTab::Ghostty("split".into()),
                tty,
            },
            socket: test.socket.clone(),
            server: test
                .run(&["display", "-p", "#{pid}"])
                .trim()
                .parse()
                .unwrap(),
            pane: "%0".into(),
            initially_blocked: false,
        };
        let route = Route::Tmux(pane.clone());
        assert_eq!(route.paces(), Some(Input::Shell));
        assert!(route.lets_text_wait());
        let current = || {
            input_pane(
                &pane.client,
                &pane.socket,
                pane.server,
                Instant::now() + LOOKUP_TIMEOUT,
                &CancelToken::never(),
            )
            .ok()
        };
        test.run(&["split-window", "-d", "/bin/cat", "-u"]);
        test.run(&["set-buffer", "unrelated"]);
        for letter in ["a", "b"] {
            assert_eq!(current().as_deref(), Some("%0"));
            assert!(pane.paste(letter, LOOKUP_TIMEOUT).is_ok());
        }
        test.run(&["select-pane", "-t", "%1"]);
        assert_eq!(current().as_deref(), Some("%1"));
        assert!(matches!(
            pane.paste("x", LOOKUP_TIMEOUT),
            Err(Undelivered::Refused(DeliveryError::TargetChanged))
        ));
        test.run(&["select-pane", "-t", "%0"]);
        test.run(&["copy-mode"]);
        assert!(current().is_none());
        let blocked = Pane::pin(pane.focus.clone(), Instant::now() + LOOKUP_TIMEOUT)
            .ok()
            .expect("pinned pane in copy mode");
        assert!(blocked.initially_blocked());
        assert!(matches!(
            pane.paste("x", LOOKUP_TIMEOUT),
            Err(Undelivered::Refused(DeliveryError::TargetChanged))
        ));
        test.run(&["send-keys", "-X", "cancel"]);
        assert_eq!(current().as_deref(), Some("%0"));
        let ready = Pane::pin(pane.focus.clone(), Instant::now() + LOOKUP_TIMEOUT)
            .ok()
            .expect("pinned pane after copy mode");
        assert!(!ready.initially_blocked());
        assert!(pane.paste("c", LOOKUP_TIMEOUT).is_ok());
        pane.server += 1;
        assert!(matches!(
            pane.paste("x", LOOKUP_TIMEOUT),
            Err(Undelivered::Refused(DeliveryError::TargetChanged))
        ));
        let capture = |id| test.run(&["capture-pane", "-p", "-t", id]);
        assert_eq!(capture("%0").trim_end(), "abc");
        assert_eq!(capture("%1").trim_end(), "");
        assert_eq!(
            test.run(&["list-buffers", "-F", "#{buffer_sample}"]).trim(),
            "unrelated"
        );
    }

    #[test]
    fn a_popup_takes_input_away_from_the_active_pane() {
        let pane = terminal_device("/dev/null").expect("a device");
        let listing = "92 0 0 attached %17 0 0\ntty /dev/null\n";

        assert_eq!(
            eligible_pane(listing, 92, [pane]).ok().as_deref(),
            Some("%17")
        );
        assert!(matches!(
            eligible_pane(listing, 92, [pane, pane + 1]),
            Err(Lookup::Elsewhere(_))
        ));
        assert_eq!(eligible_pane(listing, 92, []).ok().as_deref(), Some("%17"));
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
