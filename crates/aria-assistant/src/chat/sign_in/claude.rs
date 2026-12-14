//! `claude auth login` opens the browser itself and takes the callback.
//!
//! Its output may hold a backup link. Aria can't verify the callback that
//! link must name, so it offers none and drains the output unread.

use std::process::Command;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;

use super::{SignInError, SignInMethod, sign_in_directory};
use crate::chat::cli_child::{self, Capture, Input};

/// Runs `command`, Claude with its environment, as `claude auth login`.
pub(in crate::chat) fn sign_in(
    mut command: Command,
    method: SignInMethod,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<(), SignInError> {
    if method == SignInMethod::DeviceCode {
        return Err(SignInError::Unsupported);
    }
    let deadline = Instant::now() + timeout;
    let directory = sign_in_directory()?;
    command
        .args(["auth", "login"])
        .current_dir(directory.path());
    // Stdin stays open and unwritten: a closed one can end the CLI's wait
    // for the browser, and Aria never types a code for the user.
    let exited = cli_child::run(
        &mut command,
        Input::Pipe,
        Capture::Discard,
        deadline,
        cancel,
    )
    .map_err(|error| SignInError::cli_error(error, command.get_program(), timeout))?;
    if exited.status.success() {
        Ok(())
    } else {
        Err(SignInError::Failed)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::chat::cli_child::testing::{
        PATIENCE, detach_a_pipe_holder, fake_executable, stop_the_pipe_holder,
    };

    fn claude(directory: &Path, body: &str) -> Command {
        let script = format!("[ \"$*\" = 'auth login' ] || exit 9\n{body}");
        Command::new(fake_executable(directory, "claude", &script))
    }

    fn sign_in_with(command: Command, method: SignInMethod) -> Result<(), SignInError> {
        sign_in(command, method, PATIENCE, &CancelToken::never())
    }

    #[test]
    fn the_cli_decides_by_its_exit() {
        let directory = tempfile::tempdir().unwrap();

        let signed_in = sign_in_with(
            claude(directory.path(), "echo secret-link; echo noise >&2"),
            SignInMethod::Browser,
        );
        let failed = sign_in_with(claude(directory.path(), "exit 1"), SignInMethod::Browser);

        assert!(signed_in.is_ok(), "{signed_in:?}");
        assert!(matches!(failed, Err(SignInError::Failed)), "{failed:?}");
    }

    #[test]
    fn the_cli_runs_in_a_directory_of_its_own_that_is_gone_after() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("cwd");

        sign_in_with(
            claude(directory.path(), &format!("pwd > '{}'", log.display())),
            SignInMethod::Browser,
        )
        .expect("the sign-in succeeds");

        let cwd = std::fs::read_to_string(&log).unwrap();
        let cwd = Path::new(cwd.trim());
        assert!(
            cwd.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("aria-sign-in-")),
            "{}",
            cwd.display()
        );
        assert!(!cwd.exists());
    }

    #[test]
    fn stdin_stays_open_and_unwritten() {
        let directory = tempfile::tempdir().unwrap();
        let read = directory.path().join("stdin");
        let state = directory.path().join("state");
        // A background list reads /dev/null unless given stdin explicitly.
        let body = format!(
            "exec 3<&0\ncat <&3 > '{read}' &\nsleep 0.3\nkill $! && echo open > '{state}'",
            read = read.display(),
            state = state.display()
        );

        sign_in_with(claude(directory.path(), &body), SignInMethod::Browser)
            .expect("the sign-in succeeds");

        assert_eq!(std::fs::read(&read).unwrap(), b"");
        assert_eq!(std::fs::read_to_string(&state).unwrap(), "open\n");
    }

    #[test]
    fn a_device_code_is_refused_before_anything_runs() {
        let directory = tempfile::tempdir().unwrap();
        let ran = directory.path().join("ran");
        let command = claude(directory.path(), &format!("touch '{}'", ran.display()));

        let refused = sign_in_with(command, SignInMethod::DeviceCode);

        assert!(
            matches!(refused, Err(SignInError::Unsupported)),
            "{refused:?}"
        );
        assert!(!ran.exists());
    }

    #[test]
    fn a_missing_cli_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let binary = directory.path().join("claude");

        let missing = sign_in_with(Command::new(&binary), SignInMethod::Browser);

        assert!(
            matches!(&missing, Err(SignInError::Missing { binary: path }) if *path == binary),
            "{missing:?}"
        );
    }

    #[test]
    fn a_cli_that_never_finishes_times_out_or_cancels() {
        let directory = tempfile::tempdir().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();

        let timed_out = sign_in(
            claude(directory.path(), "sleep 30"),
            SignInMethod::Browser,
            Duration::from_millis(200),
            &CancelToken::never(),
        );
        let cancelled = sign_in(
            claude(directory.path(), "sleep 30"),
            SignInMethod::Browser,
            PATIENCE,
            &cancel,
        );

        assert!(
            matches!(timed_out, Err(SignInError::Timeout(_))),
            "{timed_out:?}"
        );
        assert!(
            matches!(cancelled, Err(SignInError::Cancelled)),
            "{cancelled:?}"
        );
    }

    #[test]
    fn too_much_output_fails_the_sign_in() {
        let directory = tempfile::tempdir().unwrap();

        let failed = sign_in_with(claude(directory.path(), "yes >&2"), SignInMethod::Browser);

        assert!(matches!(failed, Err(SignInError::Failed)), "{failed:?}");
    }

    #[test]
    fn a_detached_descendant_holding_the_pipes_does_not_hold_the_sign_in() {
        let directory = tempfile::tempdir().unwrap();
        let command = claude(directory.path(), &detach_a_pipe_holder(directory.path()));
        let started = Instant::now();

        let signed_in = sign_in_with(command, SignInMethod::Browser);

        stop_the_pipe_holder(directory.path());
        assert!(signed_in.is_ok(), "{signed_in:?}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
