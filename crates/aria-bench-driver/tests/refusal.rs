#![cfg(target_os = "macos")]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use aria_bench_driver::{Depth, Device, DriverExit, Engine, Job, write_job};
use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{Bounds, Capture, run};

#[test]
fn a_refused_whisper_job_writes_only_the_drivers_reason() {
    let directory = tempfile::tempdir().unwrap();
    let job = Job::new(
        Depth::Model,
        Engine {
            backend: "whisper".to_owned(),
            model: Some(directory.path().join("model.bin")),
            device: Some(Device::Cpu),
            language: None,
            python: None,
        },
        vec![directory.path().join("a.wav")],
        directory.path().join("readout.jsonl"),
    )
    .unwrap();
    let path = directory.path().join("job.json");
    write_job(&path, &job).unwrap();
    let mut command = Command::new(Path::new(env!("CARGO_BIN_EXE_aria-bench-driver")));
    command.arg(&path).env_clear().env("HOME", directory.path());
    let bounds = Bounds {
        timeout: Duration::from_secs(60),
        stdout: Capture::KeepTail(0),
        stderr: Capture::KeepTail(64 * 1024),
    };

    let ended = run(&mut command, &[], bounds, &CancelToken::new()).unwrap();

    assert_eq!(
        ended.status.code(),
        Some(i32::from(DriverExit::Unsupported))
    );
    assert_eq!(
        String::from_utf8_lossy(&ended.stderr),
        "aria-bench-driver: unsupported: whisper runs on the Gpu here and picks its own device\n"
    );
}
