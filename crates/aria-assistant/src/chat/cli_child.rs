//! A CLI run for status checks and sign-in, read without blocking on its
//! pipes.
//!
//! The generic process runner joins a blocking reader per pipe, so a
//! descendant that left the process group and still holds a pipe delays the
//! end until it exits. Here one thread polls nonblocking pipes, so a cancel
//! or deadline waits at most one [`POLL_SLICE`] and one bounded read. Once
//! the leader exits, the pipes are drained without waiting for their other
//! writers.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::process::{ChildProcess, ChildProcessError};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

/// The longest a wait goes without looking at the cancel and the deadline.
const POLL_SLICE: Duration = Duration::from_millis(100);

/// Past either limit the run fails: a status or a protocol message this
/// large is not one Aria understands.
const PIPE_LIMIT: usize = 64 * 1024;
const LINE_LIMIT: usize = 8 * 1024;

/// Every message is fixed: what the CLI wrote never reaches one.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CliError {
    #[error("the executable was not found")]
    Missing,

    #[error("the executable could not start")]
    Spawn(#[source] io::Error),

    #[error("its pipes failed")]
    Pipe(#[source] io::Error),

    #[error("it wrote more than Aria reads")]
    TooLarge,

    #[error("it did not finish in time")]
    TimedOut,

    #[error("it was cancelled")]
    Cancelled,

    #[error("its process could not be inspected or stopped")]
    Process(#[source] ChildProcessError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Input {
    Null,
    /// A pipe Aria holds open until the run ends and writes to only through
    /// [`CliChild::send`].
    Pipe,
}

/// The limits hold whether or not Aria keeps the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capture {
    Keep,
    Discard,
}

#[derive(Debug)]
pub(crate) struct Exited {
    pub(crate) status: ExitStatus,
    pub(crate) output_complete: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

#[derive(Debug)]
pub(crate) enum Next {
    /// A complete stdout line, without its line ending.
    Line(Vec<u8>),
    /// Stdout closed or the leader exited, with no complete lines left.
    End,
}

pub(crate) fn run(
    command: &mut Command,
    input: Input,
    capture: Capture,
    deadline: Instant,
    cancel: &CancelToken,
) -> Result<Exited, CliError> {
    if cancel.is_cancelled() {
        return Err(CliError::Cancelled);
    }
    let mut child = CliChild::spawn(command, input, capture, capture)?;
    let waited = child.wait(deadline, cancel);
    let output_complete = child.stdout.file.is_none() && child.stderr.file.is_none();
    let (stdout, stderr) = child.finish()?;
    Ok(Exited {
        status: waited?,
        output_complete,
        stdout,
        stderr,
    })
}

/// A running CLI and Aria's ends of its pipes. Only [`CliChild::finish`]
/// reports a failed cleanup. Dropping it still stops the group and reaps the
/// leader.
pub(crate) struct CliChild {
    process: ChildProcess,
    stdin: Option<File>,
    /// Written to stdin as the pipe takes it.
    outbox: Vec<u8>,
    stdout: Reader,
    stderr: Reader,
    exit: Option<ExitStatus>,
}

impl CliChild {
    pub(crate) fn spawn(
        command: &mut Command,
        input: Input,
        stdout: Capture,
        stderr: Capture,
    ) -> Result<Self, CliError> {
        command
            .stdin(match input {
                Input::Null => Stdio::null(),
                Input::Pipe => Stdio::piped(),
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = ChildProcess::spawn(command).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                CliError::Missing
            } else {
                CliError::Spawn(error)
            }
        })?;
        let pipes = (
            process.take_stdin().map(nonblocking).transpose(),
            process.take_stdout().map(nonblocking).transpose(),
            process.take_stderr().map(nonblocking).transpose(),
        );
        match pipes {
            (Ok(stdin), Ok(Some(out)), Ok(Some(err))) => Ok(Self {
                process,
                stdin,
                outbox: Vec::new(),
                stdout: Reader::new(out, stdout),
                stderr: Reader::new(err, stderr),
                exit: None,
            }),
            (stdin, out, err) => {
                process.terminate_in_place().map_err(CliError::Process)?;
                let error = [stdin.err(), out.err(), err.err()]
                    .into_iter()
                    .flatten()
                    .next()
                    .unwrap_or_else(|| io::Error::other("an output pipe is missing"));
                Err(CliError::Pipe(error))
            }
        }
    }

    /// Queues `line` and a newline for stdin. If the child closed its stdin,
    /// the line is dropped.
    pub(crate) fn send(&mut self, line: &[u8]) -> Result<(), CliError> {
        self.outbox.extend_from_slice(line);
        self.outbox.push(b'\n');
        self.flush()
    }

    pub(crate) fn wait(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<ExitStatus, CliError> {
        loop {
            check(deadline, cancel)?;
            if let Some(status) = self.exit {
                return Ok(status);
            }
            self.pump(deadline)?;
        }
    }

    /// A cancel or the deadline wins over a waiting line.
    pub(crate) fn next(
        &mut self,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Next, CliError> {
        loop {
            check(deadline, cancel)?;
            if let Some(line) = self.stdout.take_line() {
                return Ok(Next::Line(line));
            }
            if self.stdout.file.is_none() || self.exit.is_some() {
                return Ok(Next::End);
            }
            self.pump(deadline)?;
        }
    }

    /// Stops the process group, reaps the leader, then lets go of stdin and
    /// the output pipes without waiting for anyone else holding them.
    /// Returns what the kept pipes held.
    ///
    /// Stdin closes only after the group is stopped: closed first, it could
    /// set the child exiting while the group is being stopped, which macOS can
    /// report as a failed stop.
    pub(crate) fn finish(mut self) -> Result<(Vec<u8>, Vec<u8>), CliError> {
        // During a normal exit macOS can close stdout before the leader
        // is waitable and refuse a group signal in between. Give that exit
        // one poll interval, but never rely on EOF to mean the child died.
        if self.stdout.file.is_none() && self.exit.is_none() {
            self.process
                .wait_until(Instant::now() + POLL_SLICE, || false)
                .map_err(CliError::Process)?;
        }
        self.process
            .terminate_in_place()
            .map_err(CliError::Process)?;
        Ok((
            std::mem::take(&mut self.stdout.kept),
            std::mem::take(&mut self.stderr.kept),
        ))
    }

    fn pump(&mut self, deadline: Instant) -> Result<(), CliError> {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(POLL_SLICE);
        self.poll(timeout)?;
        self.stdout.read_available()?;
        self.stderr.read_available()?;
        self.flush()?;
        if self.exit.is_none()
            && let Some(status) = self.process.try_wait().map_err(CliError::Process)?
        {
            // The leader's writes landed before it exited. Anything later
            // comes from a descendant that left its group, which is not
            // waited for.
            self.stdout.read_available()?;
            self.stderr.read_available()?;
            self.exit = Some(status);
        }
        Ok(())
    }

    fn poll(&self, timeout: Duration) -> Result<(), CliError> {
        let mut fds = Vec::with_capacity(3);
        for reader in [&self.stdout, &self.stderr] {
            if let Some(file) = &reader.file {
                fds.push(PollFd::new(file, PollFlags::IN));
            }
        }
        if let Some(stdin) = &self.stdin
            && !self.outbox.is_empty()
        {
            fds.push(PollFd::new(stdin, PollFlags::OUT));
        }
        let timeout = Timespec::try_from(timeout)
            .map_err(|_| CliError::Pipe(io::Error::other("the poll timeout is out of range")))?;
        match poll(&mut fds, Some(&timeout)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => Ok(()),
            Err(error) => Err(CliError::Pipe(error.into())),
        }
    }

    fn flush(&mut self) -> Result<(), CliError> {
        while let Some(stdin) = &mut self.stdin
            && !self.outbox.is_empty()
        {
            match stdin.write(&self.outbox) {
                Ok(0) => break,
                Ok(written) => {
                    self.outbox.drain(..written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => self.stdin = None,
                Err(error) => return Err(CliError::Pipe(error)),
            }
        }
        if self.stdin.is_none() {
            self.outbox.clear();
        }
        Ok(())
    }
}

fn check(deadline: Instant, cancel: &CancelToken) -> Result<(), CliError> {
    if cancel.is_cancelled() {
        return Err(CliError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(CliError::TimedOut);
    }
    Ok(())
}

fn nonblocking(pipe: impl Into<OwnedFd>) -> io::Result<File> {
    let file = File::from(pipe.into());
    let flags = fcntl_getfl(file.as_fd())?;
    fcntl_setfl(file.as_fd(), flags | OFlags::NONBLOCK)?;
    Ok(file)
}

struct Reader {
    /// `None` only at EOF. A descendant may still write after the leader exits.
    file: Option<File>,
    capture: Capture,
    kept: Vec<u8>,
    total: usize,
    /// Bytes since the last newline.
    line: usize,
}

impl Reader {
    fn new(file: File, capture: Capture) -> Self {
        Self {
            file: Some(file),
            capture,
            kept: Vec::new(),
            total: 0,
            line: 0,
        }
    }

    /// Reads what the pipe holds now. The limits bound how long that takes,
    /// however fast the other end writes.
    fn read_available(&mut self) -> Result<(), CliError> {
        let mut chunk = [0; 8 * 1024];
        while let Some(file) = &mut self.file {
            match file.read(&mut chunk) {
                Ok(0) => self.file = None,
                Ok(read) => self.push(&chunk[..read])?,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(CliError::Pipe(error)),
            }
        }
        Ok(())
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), CliError> {
        self.total += bytes.len();
        if self.total > PIPE_LIMIT {
            return Err(CliError::TooLarge);
        }
        for &byte in bytes {
            self.line = if byte == b'\n' { 0 } else { self.line + 1 };
            if self.line > LINE_LIMIT {
                return Err(CliError::TooLarge);
            }
        }
        if self.capture == Capture::Keep {
            self.kept.extend_from_slice(bytes);
        }
        Ok(())
    }

    /// The first complete line kept, without its `\n` or `\r\n`. A last line
    /// with no newline is never complete: the writer may have been cut off.
    fn take_line(&mut self) -> Option<Vec<u8>> {
        let end = self.kept.iter().position(|&byte| byte == b'\n')?;
        let rest = self.kept.split_off(end + 1);
        let mut line = std::mem::replace(&mut self.kept, rest);
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        Some(line)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use aria_kit::cancel::CancelToken;
    use rustix::process::{Pid, Signal, kill_process};

    use super::{Capture, Input, run};

    pub(crate) const PATIENCE: Duration = Duration::from_secs(5);

    /// Writes `body` as an executable `#!/bin/sh` script.
    pub(crate) fn fake_executable(directory: &Path, name: &str, body: &str) -> PathBuf {
        // On Linux, running a file fails with "Text file busy" while any
        // process holds it open for writing. A child another test forks
        // keeps this process's open files until it execs. So a shell
        // writes the script, and this process never opens it.
        let path = directory.join(name);
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", r#"printf '%s\n' "$2" > "$1" && chmod 755 "$1""#, "sh"])
            .arg(&path)
            .arg(format!("#!/bin/sh\n{body}"));
        let written = run(
            &mut command,
            Input::Null,
            Capture::Discard,
            Instant::now() + PATIENCE,
            &CancelToken::never(),
        )
        .expect("the script should be written");
        assert!(written.status.success());
        path
    }

    /// Shell lines that start a process in a session of its own, outside
    /// the script's process group, holding stdout and stderr for 30 s.
    /// The script goes on once the process has left the group, and its pid
    /// is in `directory/detached`.
    pub(crate) fn detach_a_pipe_holder(directory: &Path) -> String {
        let ready = directory.join("detached.ready");
        let pid = directory.join("detached");
        format!(
            r#"perl -e 'use POSIX; POSIX::setsid(); open my $f, ">", $ARGV[0]; close $f; sleep 30' '{ready}' &
echo $! > '{pid}'
while [ ! -e '{ready}' ]; do sleep 0.01; done"#,
            ready = ready.display(),
            pid = pid.display()
        )
    }

    pub(crate) fn stop_the_pipe_holder(directory: &Path) {
        let pid = std::fs::read_to_string(directory.join("detached"))
            .expect("the holder's pid should be recorded");
        let pid = Pid::from_raw(pid.trim().parse().expect("the pid should be a number"))
            .expect("the pid should be valid");
        kill_process(pid, Signal::KILL).expect("the holder should still run");
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use rustix::process::{Pid, test_kill_process};

    use super::testing::{PATIENCE, detach_a_pipe_holder, stop_the_pipe_holder};
    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn run_sh(script: &str, deadline: Instant, cancel: &CancelToken) -> Result<Exited, CliError> {
        run(
            &mut sh(script),
            Input::Null,
            Capture::Keep,
            deadline,
            cancel,
        )
    }

    fn soon() -> Instant {
        Instant::now() + PATIENCE
    }

    #[test]
    fn both_pipes_are_kept_apart_to_the_exit() {
        let exited = run_sh(
            "printf out; printf err >&2; exit 3",
            soon(),
            &CancelToken::never(),
        )
        .expect("the run should end");

        assert_eq!(exited.status.code(), Some(3));
        assert_eq!(exited.stdout, b"out");
        assert_eq!(exited.stderr, b"err");
    }

    #[test]
    fn a_missing_executable_is_told_apart() {
        let mut command = Command::new("/nonexistent/aria-cli");
        let error = run(
            &mut command,
            Input::Null,
            Capture::Keep,
            soon(),
            &CancelToken::never(),
        )
        .expect_err("nothing should run");

        assert!(matches!(error, CliError::Missing), "{error:?}");
    }

    #[test]
    fn output_past_a_limit_fails() {
        // `yes` writes short lines. A single unbroken line is the other way
        // past a limit.
        for script in [
            "yes | head -c 70000",
            "yes >&2",
            "head -c 9000 /dev/zero | tr '\\0' x",
        ] {
            let error =
                run_sh(script, soon(), &CancelToken::never()).expect_err("the output is too large");
            assert!(matches!(error, CliError::TooLarge), "{script}: {error:?}");
        }
    }

    #[test]
    fn output_within_the_limits_is_kept() {
        let exited = run_sh(
            "head -c 8192 /dev/zero | tr '\\0' x; echo; yes | head -c 50000 >&2",
            soon(),
            &CancelToken::never(),
        )
        .expect("the output fits");

        assert_eq!(exited.stdout.len(), 8193);
        assert_eq!(exited.stderr.len(), 50000);
    }

    #[test]
    fn a_child_that_never_reads_its_input_still_stops_promptly() {
        let input = vec![b'x'; 256 * 1024];
        // Stops a child that never reads, with more queued for it than a
        // pipe holds, and says how, once 200 ms have passed.
        let stop = |deadline: Instant, cancel: &CancelToken| {
            let mut command = sh("exec sleep 30");
            let mut child =
                CliChild::spawn(&mut command, Input::Pipe, Capture::Keep, Capture::Keep)
                    .expect("the child starts");
            let started = Instant::now();

            child.send(&input).expect("the pipe takes what fits");
            let error = child
                .wait(deadline, cancel)
                .expect_err("the wait ends early");
            child.finish().expect("cleanup succeeds");

            assert!(started.elapsed() < Duration::from_millis(200) + 3 * POLL_SLICE);
            error
        };

        let timed_out = stop(
            Instant::now() + Duration::from_millis(200),
            &CancelToken::never(),
        );
        let cancel = CancelToken::new();
        let canceller = {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                cancel.cancel();
            })
        };
        let cancelled = stop(soon(), &cancel);
        canceller.join().expect("the canceller finishes");

        assert!(matches!(timed_out, CliError::TimedOut), "{timed_out:?}");
        assert!(matches!(cancelled, CliError::Cancelled), "{cancelled:?}");
    }

    #[test]
    fn a_child_writing_without_end_still_cancels_promptly() {
        let cancel = CancelToken::new();
        let canceller = {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(300));
                cancel.cancel();
            })
        };
        let started = Instant::now();

        let error = run_sh(
            "while :; do echo x; echo y >&2; sleep 0.01; done",
            soon(),
            &cancel,
        )
        .expect_err("the run is cancelled");

        canceller.join().expect("the canceller finishes");
        assert!(matches!(error, CliError::Cancelled), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_deadline_ends_a_silent_child() {
        let started = Instant::now();
        let error = run_sh(
            "sleep 30",
            Instant::now() + Duration::from_millis(200),
            &CancelToken::never(),
        )
        .expect_err("the run times out");

        assert!(matches!(error, CliError::TimedOut), "{error:?}");
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_cancelled_run_reaps_the_leader() {
        let directory = tempfile::tempdir().unwrap();
        let pid_file = directory.path().join("pid");
        let mut command = sh(&format!(
            "echo $$ > '{}'; exec sleep 30",
            pid_file.display()
        ));
        let mut child = CliChild::spawn(&mut command, Input::Pipe, Capture::Keep, Capture::Keep)
            .expect("the child starts");
        // The shell creates the file before it writes the pid, so wait for
        // the pid itself.
        let started = Instant::now();
        while std::fs::metadata(&pid_file).map_or(true, |file| file.len() == 0)
            && started.elapsed() < PATIENCE
        {
            thread::sleep(Duration::from_millis(10));
        }
        let cancel = CancelToken::new();
        cancel.cancel();

        let error = child
            .wait(soon(), &cancel)
            .expect_err("the wait is cancelled");
        child.finish().expect("cleanup succeeds");

        assert!(matches!(error, CliError::Cancelled), "{error:?}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
        assert!(
            test_kill_process(pid).is_err(),
            "the leader should be reaped, not left a zombie"
        );
    }

    #[test]
    fn a_detached_descendant_holding_the_pipes_does_not_hold_the_end() {
        let directory = tempfile::tempdir().unwrap();
        let started = Instant::now();

        let exited = run_sh(
            &format!("{}\necho done", detach_a_pipe_holder(directory.path())),
            soon(),
            &CancelToken::never(),
        );

        stop_the_pipe_holder(directory.path());
        let exited = exited.expect("the run should end with its leader");
        assert!(exited.status.success());
        assert_eq!(exited.stdout, b"done\n");
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn lines_split_across_reads_arrive_whole_without_their_endings() {
        let mut command = sh("printf 'one\\r\\ntw'; sleep 0.2; printf 'o\\nthree'");
        let mut child = CliChild::spawn(&mut command, Input::Null, Capture::Keep, Capture::Keep)
            .expect("the child starts");
        let never = CancelToken::never();
        let mut seen = Vec::new();

        while let Next::Line(line) = child.next(soon(), &never).expect("the child runs") {
            seen.push(String::from_utf8(line).unwrap());
        }
        child.finish().expect("cleanup succeeds");

        assert_eq!(seen, ["one", "two"]);
    }

    #[test]
    fn sent_lines_reach_the_child_in_order() {
        let mut command = sh("read a; read b; echo \"$b $a\"; exec sleep 30");
        let mut child = CliChild::spawn(&mut command, Input::Pipe, Capture::Keep, Capture::Keep)
            .expect("the child starts");
        let never = CancelToken::never();

        child.send(b"first").unwrap();
        child.send(b"second").unwrap();
        let next = child.next(soon(), &never).expect("the child answers");
        child.finish().expect("cleanup succeeds");

        assert!(matches!(next, Next::Line(line) if line == b"second first"));
    }
}
