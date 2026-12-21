//! One assistant run: spawn, feed the prompt on stdin, collect what came back.

use std::process::{Command, ExitStatus};
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::process::{self, Bounds, Capture, RunError};

use super::AssistantError;

/// Caps retained stdout; exceeding it requests termination of the child.
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;

/// Stderr is discarded so arbitrary CLI output never leaks into chat events or logs.
#[derive(Debug)]
pub(crate) struct Output {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
}

impl Output {
    pub(crate) fn reply<T>(&self, parsed: Result<T, AssistantError>) -> Result<T, AssistantError> {
        match parsed {
            Err(AssistantError::Malformed(_)) if !self.status.success() => Err(self.failure()),
            parsed => parsed,
        }
    }

    /// The failure a run reports when its output holds no better reason.
    pub(super) fn failure(&self) -> AssistantError {
        AssistantError::Failed(format!("exited with {}", self.status))
    }
}

pub(super) type LineListener<'a> = &'a mut (dyn FnMut(&str) + Send + 'a);

/// Hands each stdout line to `on_line` as it lands. Bytes that are not UTF-8
/// reach `on_line` and the output as replacement characters.
pub(super) fn run_cli(
    command: &mut Command,
    stdin_text: &str,
    on_line: Option<LineListener<'_>>,
    cancel: &CancelToken,
    timeout: Duration,
) -> Result<Output, AssistantError> {
    let binary = command.get_program().to_owned();
    let bounds = Bounds {
        timeout,
        stdout: Capture::FailAbove(MAX_OUTPUT_BYTES),
        stderr: Capture::KeepHead(0),
    };
    let input = stdin_text.as_bytes();
    let output = if let Some(on_line) = on_line {
        let mut lines = Lines {
            pending: Vec::new(),
            on_line,
        };
        let result = process::run_with_listener(command, input, bounds, cancel, |bytes| {
            lines.push(bytes);
        });
        if result.is_ok() {
            lines.finish();
        }
        result
    } else {
        process::run(command, input, bounds, cancel)
    }
    .map_err(|error| match error {
        RunError::Spawn(source) if source.kind() == std::io::ErrorKind::NotFound => {
            AssistantError::Missing {
                binary: binary.into(),
            }
        }
        RunError::TimedOut(timeout) => AssistantError::Timeout(timeout),
        RunError::Cancelled => AssistantError::Cancelled,
        error => AssistantError::Run(error),
    })?;
    Ok(Output {
        status: output.status,
        stdout: text(output.stdout),
    })
}

/// Converts without copying unless the bytes are not UTF-8, since stdout can
/// run to several megabytes.
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// `pending` never outgrows the stdout cap, since `run` forwards no more than
/// the cap.
struct Lines<F> {
    pending: Vec<u8>,
    on_line: F,
}

impl<F: FnMut(&str)> Lines<F> {
    fn push(&mut self, mut bytes: &[u8]) {
        while let Some(end) = bytes.iter().position(|&byte| byte == b'\n') {
            self.pending.extend_from_slice(&bytes[..end]);
            self.deliver();
            bytes = &bytes[end + 1..];
        }
        self.pending.extend_from_slice(bytes);
    }

    fn finish(mut self) {
        if !self.pending.is_empty() {
            self.deliver();
        }
    }

    fn deliver(&mut self) {
        (self.on_line)(String::from_utf8_lossy(&self.pending).trim_end_matches('\r'));
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use super::*;

    const PATIENCE: Duration = Duration::from_secs(5);

    fn run_script(
        script: &str,
        listener: Option<LineListener<'_>>,
    ) -> Result<Output, AssistantError> {
        run_cli(
            Command::new("sh").args(["-c", script]),
            "",
            listener,
            &CancelToken::never(),
            PATIENCE,
        )
    }

    #[test]
    fn the_listener_gets_lines_in_order_including_the_unterminated_tail() {
        let mut seen = Vec::new();

        let output = run_script(
            "echo one; echo two; printf tail",
            Some(&mut |line| seen.push(line.to_owned())),
        )
        .expect("the run should end");

        assert_eq!(seen, ["one", "two", "tail"]);
        assert_eq!(output.stdout, "one\ntwo\ntail");
    }

    #[test]
    fn a_child_that_writes_past_the_cap_is_refused_and_stopped() {
        // `yes` would run forever: the overflow, not the deadline, ends it.
        let started = Instant::now();

        let error = run_script("yes", None).expect_err("the output is too large");

        assert!(
            matches!(error, AssistantError::Run(RunError::OutputTooLarge { .. })),
            "{error:?}"
        );
        assert!(started.elapsed() < PATIENCE);
    }

    #[test]
    fn a_line_cut_by_the_cap_never_reaches_the_listener() {
        let bytes = MAX_OUTPUT_BYTES + 1;
        let mut lines = 0;

        let error = run_script(
            &format!("head -c {bytes} /dev/zero"),
            Some(&mut |_| lines += 1),
        )
        .expect_err("the output is too large");

        assert!(
            matches!(error, AssistantError::Run(RunError::OutputTooLarge { .. })),
            "{error:?}"
        );
        assert_eq!(lines, 0);
    }

    #[test]
    fn line_endings_and_bad_bytes_do_not_reach_the_listener() {
        let mut seen = Vec::new();

        run_script(
            "printf 'a\\r\\nb\\377\\n'",
            Some(&mut |line| seen.push(line.to_owned())),
        )
        .expect("the run should end");

        assert_eq!(seen, ["a", "b\u{fffd}"]);
    }

    #[test]
    fn a_failure_names_the_exit_and_quotes_neither_pipe() {
        let output = run_script("echo secret-out; echo secret-err >&2; exit 3", None)
            .expect("the run should end");

        let error = output
            .reply::<()>(Err(AssistantError::Malformed("no envelope".to_owned())))
            .expect_err("a failed run with no reply fails");

        let message = error.to_string();
        assert!(matches!(error, AssistantError::Failed(_)), "{error:?}");
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[test]
    fn a_cancelled_run_stops_the_child_and_returns() {
        let mut command = Command::new("sleep");
        command.arg("30");
        let cancel = CancelToken::new();
        let canceller = {
            let cancel = cancel.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(100));
                cancel.cancel();
            })
        };
        let started = Instant::now();

        let error =
            run_cli(&mut command, "", None, &cancel, PATIENCE).expect_err("the run is cancelled");

        canceller.join().expect("the canceller finishes");
        assert!(matches!(error, AssistantError::Cancelled), "{error:?}");
        assert!(started.elapsed() < PATIENCE);
    }
}
