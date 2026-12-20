use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use aria::commands::{self, Cli};
use aria::primitives::cancel::CancelToken;
use aria::primitives::process::{self, Bounds, Capture, ChildProcess, WaitOutcome};
use aria_daemon::{Daemon, DaemonSession, DictationOutcome, DictationRequest, StopMode};
use aria_testkit::{Sandbox, wait_until_ready};
use clap::Parser;

const TIMEOUT: Duration = Duration::from_secs(60);
const BIND: &str = "ARIA_TEST_BIND";

fn cli(sandbox: &Sandbox) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aria"));
    sandbox.apply(&mut command);
    command
}

fn run(command: &mut Command, input: &[u8]) -> Vec<u8> {
    let output = process::run(
        command,
        input,
        Bounds {
            timeout: TIMEOUT,
            stdout: Capture::FailAbove(32 * 1024),
            stderr: Capture::KeepTail(8 * 1024),
        },
        &CancelToken::never(),
    )
    .unwrap();
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[test]
#[ignore = "requires ARIA_TEST_WHISPER_MODEL and real native inference"]
fn desktop_dictates_through_a_server_without_local_stt() {
    let model = std::env::var_os("ARIA_TEST_WHISPER_MODEL")
        .expect("set ARIA_TEST_WHISPER_MODEL to the test model");
    let model = aria_testkit::toml_string(&Path::new(&model).display().to_string()).unwrap();
    let server = Sandbox::create_without_keychain(&format!(
        "[stt]\nbackend = \"whisper\"\nmodel = {model}\n"
    ))
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let endpoint = format!("https://{address}");
    let server_log = server.home_path().join("inference.log");
    let mut command = server.test_command("serve_probe");
    command
        .arg("--nocapture")
        .env(BIND, address.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&server_log).unwrap());
    let mut host = ChildProcess::spawn(&mut command).unwrap();
    if let Err(error) = wait_until_ready(&mut host, TIMEOUT, || {
        std::fs::read_to_string(&server_log)
            .unwrap()
            .contains("inference server ready")
    }) {
        panic!(
            "server did not become ready: {error}\n{}",
            std::fs::read_to_string(&server_log).unwrap()
        );
    }
    let invitation = run(
        cli(&server).args(["remote", "invite", "--endpoint", &endpoint]),
        &[],
    );
    let audio =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../aria-wake/tests/fixtures/negative.wav");
    let audio = aria_testkit::toml_string(&audio.display().to_string()).unwrap();
    let device = Sandbox::create_without_keychain(&format!(
        "[capture]\nbackend = \"wav_file\"\npath = {audio}\n[wake]\nenabled = false\n"
    ))
    .unwrap();
    run(
        device.test_command("pair_probe").arg("--nocapture"),
        &invitation,
    );
    run(cli(&device).args(["setup", "--server"]), &[]);
    run(device.test_command("desktop_probe").arg("--nocapture"), &[]);
    assert!(!device.home_path().join(".aria/models").exists());
    host.request_termination().unwrap();
    assert!(matches!(
        host.wait_until(Instant::now() + TIMEOUT, || false).unwrap(),
        WaitOutcome::Exited(status) if status.success()
    ));
}

// HOME alone cannot isolate the default Keychain. Each process that uses
// keys must opt in before it constructs a secret or opens the daemon.
fn isolate_secrets() {
    let home = aria::primitives::user_home::resolve().unwrap();
    assert_eq!(home.parent(), Some(std::env::temp_dir().as_path()));
    assert_eq!(std::env::var("ARIA_UNATTENDED").unwrap(), "1");
    aria_platform::secret::keep_in_files_for_tests();
}

#[test]
#[ignore = "runs inside an isolated server home"]
fn serve_probe() {
    isolate_secrets();
    let address = std::env::var(BIND).unwrap();
    assert!(address.parse::<SocketAddr>().unwrap().ip().is_loopback());
    commands::run(Cli::parse_from(["aria", "serve", "--bind", &address])).unwrap();
}

#[test]
#[ignore = "runs inside an isolated desktop home"]
fn pair_probe() {
    isolate_secrets();
    commands::run(Cli::parse_from(["aria", "remote", "pair"])).unwrap();
}

#[test]
#[ignore = "runs inside an isolated desktop home"]
fn desktop_probe() {
    isolate_secrets();
    let daemon = Daemon::open().unwrap().spawn().unwrap();
    let session = DaemonSession::open().unwrap();
    let outcome = session
        .request_dictation(
            DictationRequest {
                route: aria_daemon::DictationRoute::TranscriptOnly,
                ..DictationRequest::new(StopMode::Manual)
            },
            |_| {},
        )
        .unwrap();
    let DictationOutcome::Completed(result) = outcome else {
        panic!("dictation did not complete");
    };
    assert!(!result.text.is_empty());
    drop(session);
    daemon.stop().unwrap();
}
