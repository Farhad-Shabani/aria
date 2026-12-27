use std::fs::File;
use std::io::{ErrorKind, Write};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags};

use super::super::time_left;
use super::cursor::RED;
use super::{Tty, proc_info, session_of, terminal_device};
use crate::process::children;

const WRITE_BUDGET: Duration = Duration::from_millis(250);
const RESTORE: &str = "\x1b]112\x07";

pub(in crate::delivery::macos) struct WebCursor {
    app: u32,
    state: State,
}

enum State {
    Away,
    Red(Tty),
    /// Retrying on every poll would rescan the app's processes.
    Unmarked,
}

impl WebCursor {
    pub(in crate::delivery::macos) fn new(app: u32) -> Self {
        Self {
            app,
            state: State::Away,
        }
    }

    pub(in crate::delivery::macos) fn mark(&mut self, cancel: &CancelToken) {
        if !matches!(self.state, State::Away) || cancel.is_cancelled() {
            return;
        }
        let marked = only_terminal(self.app).and_then(|tty| {
            // A failed write may still have set the colour.
            if let Err(reason) = tty.write(&format!("\x1b]12;{RED}\x07")) {
                let _ = tty.write(RESTORE);
                return Err(reason);
            }
            Ok(tty)
        });
        self.state = match marked {
            Ok(tty) => State::Red(tty),
            Err(reason) => {
                tracing::debug!(reason, "the terminal's cursor stays as it is");
                State::Unmarked
            }
        };
    }

    pub(in crate::delivery::macos) fn is_red(&self) -> bool {
        matches!(self.state, State::Red(_))
    }

    pub(in crate::delivery::macos) fn restore(&mut self) {
        if let State::Red(tty) = std::mem::replace(&mut self.state, State::Away)
            && let Err(reason) = tty.write(RESTORE)
        {
            tracing::debug!(reason, "the terminal's cursor may still be red");
        }
    }
}

impl Drop for WebCursor {
    fn drop(&mut self) {
        self.restore();
    }
}

/// The xterm.js input doesn't identify its tty.
fn only_terminal(app: u32) -> Result<Tty, &'static str> {
    let app = i32::try_from(app).map_err(|_| "process id out of range")?;
    // Helpers can inherit the launching shell's tty.
    let own = proc_info::terminal(app);
    let mut found = None;
    let mut pending = children(app);
    while let Some(pid) = pending.pop() {
        let device = proc_info::terminal(pid).filter(|&device| Some(device) != own);
        match (device, found) {
            (None, _) => pending.extend(children(pid)),
            (Some(device), Some(other)) if device != other => {
                return Err("the app runs several terminals");
            }
            (Some(device), _) => found = Some(device),
        }
    }
    let device = found.ok_or("the app runs no terminal")?;
    let path = format!("/dev/ttys{:03}", rustix::fs::minor(device.cast_signed()));
    if terminal_device(&path) != Some(device) {
        return Err("the terminal has no known path");
    }
    Tty::pin(path)
}

impl Tty {
    fn write(&self, sequence: &str) -> Result<(), &'static str> {
        let deadline = Instant::now() + WRITE_BUDGET;
        let flags = OFlags::WRONLY | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut display = rustix::fs::open(&self.path, flags, Mode::empty())
            .map(File::from)
            .map_err(|_| "the terminal can't be opened")?;
        if session_of(&self.path)? != self.session {
            return Err("another session holds the tty");
        }
        let mut left = sequence.as_bytes();
        while !left.is_empty() {
            match display.write(left) {
                Ok(0) => return Err("the terminal takes no output"),
                Ok(written) => left = &left[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let wait = Timespec::try_from(time_left(deadline)?)
                        .map_err(|_| "the wait is out of range")?;
                    let _ = poll(&mut [PollFd::new(&display, PollFlags::OUT)], Some(&wait));
                }
                Err(_) => return Err("the terminal takes no output"),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;

    use aria_primitives::process::ChildProcess;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(5);
    const MARK: &str = "\x1b]12;#ff3b30\x07";
    const IDLE: &str = "/bin/sh -c 'echo ready; exec cat'";

    struct App {
        _process: ChildProcess,
        output: mpsc::Receiver<Vec<u8>>,
        shown: Vec<u8>,
    }

    impl App {
        fn start(terminals: usize, program: &str, ready: &str) -> (Self, WebCursor) {
            let helper = format!("/usr/bin/script -q /dev/null {program} <&3 & ");
            let mut process = ChildProcess::spawn(
                Command::new("/bin/sh")
                    .args([
                        "-c",
                        &format!("echo $$; exec 3<&0; {} wait", helper.repeat(terminals)),
                    ])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null()),
            )
            .expect("an app");
            let mut stdout = process.take_stdout().expect("its output");
            let (send, output) = mpsc::channel();
            thread::spawn(move || {
                let mut buffer = [0; 4096];
                while let Ok(read @ 1..) = stdout.read(&mut buffer) {
                    if send.send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            });
            let mut app = Self {
                _process: process,
                output,
                shown: Vec::new(),
            };
            let pid = app.wait_for("\n").parse().expect("its process id");
            for _ in 0..terminals {
                app.wait_for(ready);
            }
            (app, WebCursor::new(pid))
        }

        fn wait_for(&mut self, expected: &str) -> String {
            let deadline = Instant::now() + TIMEOUT;
            let mut searched = 0;
            loop {
                let mut windows = self.shown[searched..].windows(expected.len());
                if let Some(at) = windows.position(|window| window == expected.as_bytes()) {
                    let at = searched + at;
                    let rest = self.shown.split_off(at + expected.len());
                    let mut before = std::mem::replace(&mut self.shown, rest);
                    before.truncate(at);
                    return String::from_utf8(before).expect("text");
                }
                searched = self.shown.len().saturating_sub(expected.len() - 1);
                // Continuous output can keep recv_timeout from timing out.
                let left = time_left(deadline).expect("the expected output in time");
                let more = self.output.recv_timeout(left).expect("the expected output");
                self.shown.extend(more);
            }
        }
    }

    #[test]
    fn the_cursor_is_red_only_while_its_terminal_is_dictated_into() {
        let (mut app, mut cursor) = App::start(1, IDLE, "ready");

        cursor.mark(&CancelToken::never());
        cursor.mark(&CancelToken::never());
        app.wait_for(MARK);
        assert!(cursor.is_red());
        cursor.restore();
        assert!(!app.wait_for(RESTORE).contains(MARK));
        assert!(!cursor.is_red());

        cursor.mark(&CancelToken::never());
        app.wait_for(MARK);
        drop(cursor);
        app.wait_for(RESTORE);
    }

    #[test]
    fn a_terminal_busy_with_output_still_gets_its_cursor_back() {
        let (mut app, mut cursor) = App::start(1, "/usr/bin/yes", "y");

        cursor.mark(&CancelToken::never());
        app.wait_for(MARK);
        drop(cursor);
        app.wait_for(RESTORE);
    }

    #[test]
    fn no_cursor_changes_unless_one_terminal_must_be_the_focused_one() {
        let (_app, mut cursor) = App::start(2, IDLE, "ready");
        cursor.mark(&CancelToken::never());
        assert!(!cursor.is_red());
    }
}
