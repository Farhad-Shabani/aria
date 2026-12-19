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
            agreement: None,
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

#[cfg(not(feature = "latency-bench"))]
#[test]
fn a_driver_without_latency_bench_refuses_a_latency_job_before_its_timeline() {
    use aria_bench_driver::{
        Delivery, LatencyJob, LatencyTrial, Origin, Output, Pacing, Runner, write_latency_job,
    };

    let directory = tempfile::tempdir().unwrap();
    let timeline = directory.path().join("timeline.jsonl");
    let job = LatencyJob::new(
        Depth::Pipeline {
            delivery: Delivery::Streaming,
            application: None,
        },
        Engine {
            backend: "parakeet".to_owned(),
            model: Some(directory.path().join("model")),
            device: Some(Device::Cpu),
            language: None,
            python: None,
            agreement: None,
        },
        Runner::Pipeline,
        Output::Field,
        Pacing {
            origin: Origin::Press,
            release_delay_ms: 100,
            chunk_samples: 1_600,
        },
        vec![LatencyTrial {
            trial: 0,
            audio: directory.path().join("a.wav"),
            padding_samples: 0,
        }],
        timeline.clone(),
    )
    .unwrap();
    let path = directory.path().join("job.json");
    write_latency_job(&path, &job).unwrap();
    let mut command = Command::new(Path::new(env!("CARGO_BIN_EXE_aria-bench-driver")));
    command.arg(&path).env_clear().env("HOME", directory.path());
    let bounds = Bounds {
        timeout: Duration::from_secs(60),
        stdout: Capture::KeepTail(64 * 1024),
        stderr: Capture::KeepTail(64 * 1024),
    };

    let ended = run(&mut command, &[], bounds, &CancelToken::new()).unwrap();

    assert_eq!(
        ended.status.code(),
        Some(i32::from(DriverExit::Unsupported))
    );
    assert!(
        String::from_utf8_lossy(&ended.stderr).contains("built without latency-bench"),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert!(ended.stdout.is_empty(), "no barrier line opens a field");
    assert!(!timeline.exists());
}

#[test]
fn the_accessibility_probe_answers_without_a_job() {
    let mut command = Command::new(Path::new(env!("CARGO_BIN_EXE_aria-bench-driver")));
    command.arg(aria_platform::accessibility::CHECK_SUBCOMMAND);
    let bounds = Bounds {
        timeout: Duration::from_secs(60),
        stdout: Capture::KeepTail(0),
        stderr: Capture::KeepTail(64 * 1024),
    };

    let ended = run(&mut command, &[], bounds, &CancelToken::new()).unwrap();

    assert_eq!(
        ended.status.code(),
        Some(aria_platform::accessibility::Trust::in_process().exit_code())
    );
    assert_eq!(String::from_utf8_lossy(&ended.stderr), "");
}
