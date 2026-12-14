use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use aria::primitives::process::{ChildProcess, WaitOutcome};
use aria_testkit::Sandbox;

fn run_with_stdout_closed(args: &[&str]) -> (ExitStatus, String) {
    let sandbox = Sandbox::create("").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut command = Command::new(env!("CARGO_BIN_EXE_aria"));
    sandbox.apply(&mut command);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(Stdio::piped());
    let mut child = ChildProcess::spawn(&mut command).unwrap();
    let mut stderr = child.take_stderr().unwrap();
    let outcome = child
        .wait_until(Instant::now() + Duration::from_secs(30), || false)
        .unwrap();
    let WaitOutcome::Exited(status) = outcome else {
        panic!("{args:?} should exit, not {outcome:?}");
    };
    let mut printed = String::new();
    std::io::Read::read_to_string(&mut stderr, &mut printed).unwrap();
    (status, printed)
}

#[test]
fn a_reader_that_closes_stdout_early_leaves_the_exit_status_to_the_command() {
    let (listed, printed) = run_with_stdout_closed(&["prompt", "list"]);
    assert!(listed.success(), "{listed}: {printed}");
    assert_eq!(printed, "");

    // A fresh home has no models, so doctor reports failed checks.
    let (checked, printed) = run_with_stdout_closed(&["doctor"]);
    assert_eq!(checked.code(), Some(1), "{printed}");
}
