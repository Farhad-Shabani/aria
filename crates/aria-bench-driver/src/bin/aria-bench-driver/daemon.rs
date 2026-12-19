use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context;
use aria_bench_driver::{
    Delivery, Depth, Engine, LatencyJob, ModelIdentity, OwnVoice, OwnVoiceIdentity, Runner,
    TimelineTrial, TrialOutcome,
};
use aria_daemon::{
    ClientError, Daemon, DaemonLifetime, DaemonSession, DeliveryMode, DictationOutcome,
    DictationRequest, DictationRoute, HostedCapture, HostedPress, StopMode,
};
use aria_kit::audio::Inputs;
use aria_kit::primitives::error_chain;
use aria_kit::primitives::private_fs;
use aria_platform::delivery::DeliveryError;
use aria_platform::runtime::RuntimePaths;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{DictationOverrides, LocalStt};
use aria_voice::dictation::{Attempt, DeliveryWatch, ProjectChoice};
use aria_voice::speaker::{Role, read_enrolled};
use tracing::subscriber::SetGlobalDefaultError;

use crate::delivery::Attempts;
use crate::engine::Resolved;
use crate::latency::{Recording, Timing, Trial, delivery_factory, output_mode};
use crate::marks::MarkLayer;
use crate::replay::{Cue, Uptime};
use crate::run::Startup;
use crate::{Failure, Unsupported};

const HISTORY_ENABLED: bool = false;

pub(crate) type Guard = fn(Option<u32>) -> Result<(), DeliveryError>;

pub(crate) fn admit(_process: Option<u32>) -> Result<(), DeliveryError> {
    Ok(())
}

pub(crate) fn run_with(
    job: &LatencyJob,
    home: &Path,
    listen: impl FnOnce(MarkLayer) -> Result<(), SetGlobalDefaultError>,
    input: impl BufRead,
    out: &mut impl Write,
    guard: Guard,
) -> Result<Startup, Failure> {
    let started = Instant::now();
    let Runner::Daemon {
        home: sandbox,
        own_voice,
    } = job.runner()
    else {
        return Err(Unsupported("this host runs only a daemon job".to_owned()).into());
    };
    let own_voice = own_voice.as_ref();
    if home != sandbox {
        return Err(Failure::Usage(anyhow::anyhow!(
            "a daemon reads its home from HOME, so this job runs with HOME at its sandbox {}, \
             not {}",
            sandbox.display(),
            home.display()
        )));
    }
    let timing = Timing::new(listen)?;
    let clock = timing.clock;
    let delivery = match job.depth() {
        Depth::Pipeline {
            delivery,
            application: None,
        } => *delivery,
        depth => {
            return Err(Unsupported(format!(
                "this driver hosts a daemon only at the pipeline depth for the app in front, \
                 not {}",
                depth.name()
            ))
            .into());
        }
    };
    if delivery_factory(job.output(), home)?.is_none() {
        return Err(Failure::Usage(anyhow::anyhow!(
            "a daemon block delivers through the platform, so it has no memory output"
        )));
    }
    let output_mode = output_mode(job.output());
    let own_voice_identity = own_voice.map(owner_ready).transpose()?;
    let (recording, _) = Recording::prepare(job, home, delivery, timing)?;
    write_settings(sandbox, job.engine(), &recording.resolved, own_voice)?;
    // The daemon loads its storage key at startup even with history off.
    #[cfg(target_os = "macos")]
    aria_testkit::create_login_keychain(sandbox)
        .context("creating the sandbox's Keychain")
        .map_err(Failure::Failed)?;
    // Putting the socket under the sandbox can exceed the socket path limit.
    let runtime = tempfile::Builder::new()
        .prefix("aria-bench-daemon")
        .tempdir()
        .context("creating the daemon's runtime folder")
        .map_err(Failure::Failed)?;

    let capture = HostedCapture::new();
    let watched = Watched {
        clock,
        guard,
        current: Arc::default(),
    };
    let loading = Instant::now();
    let daemon = Daemon::builder()
        .runtime_dir(runtime.path())
        .lifetime(DaemonLifetime::Persistent)
        .with_hosted_capture(capture.clone())
        .with_delivery_watch(Arc::new(watched.clone()))
        .open()
        .context("opening the daemon")
        .map_err(Failure::Failed)?
        .spawn()
        .context("starting the daemon")
        .map_err(Failure::Failed)?;
    let paths = RuntimePaths::in_directory(runtime.path().to_owned())
        .prepare()
        .context("reading the daemon's runtime folder")
        .map_err(Failure::Failed)?;
    let session = DaemonSession::connect_at(&paths)
        .context("connecting to the daemon")
        .map_err(Failure::Failed)?;
    let load = loading.elapsed();
    let hashing = Instant::now();
    let model = ModelIdentity::inspect(&recording.resolved.model)
        .context("reading the model's files")
        .map_err(Failure::Failed)?;
    let fingerprint = hashing.elapsed();
    let startup = Startup {
        load,
        warmup: Duration::ZERO,
        fingerprint,
        other: started.elapsed().saturating_sub(load + fingerprint),
    };

    // The frontmost app determines the writing style for each press.
    let header = recording.header(model, &startup, None, own_voice_identity);
    let hosted = Hosted {
        session,
        capture,
        watched,
        request: DictationRequest {
            stop_mode: StopMode::Manual,
            route: DictationRoute::Deliver(DictationOverrides {
                output_mode: Some(output_mode),
                delivery_mode: Some(match delivery {
                    Delivery::Streaming => DeliveryMode::Streaming,
                    Delivery::Complete => DeliveryMode::Complete,
                }),
            }),
            project: ProjectChoice::Off,
            inputs: Inputs::Any,
        },
    };
    recording.record(
        header,
        || input,
        out,
        |trial, attempts| hosted.run(trial, attempts),
    )?;
    drop(hosted);
    daemon
        .stop()
        .context("stopping the daemon")
        .map_err(Failure::Failed)?;
    Ok(startup)
}

fn write_settings(
    sandbox: &Path,
    engine: &Engine,
    resolved: &Resolved,
    own_voice: Option<&OwnVoice>,
) -> Result<(), Failure> {
    let path = aria_settings::default_path(sandbox);
    let unusable = |reason: &str| {
        Failure::Usage(anyhow::anyhow!(
            "the sandbox settings {} {reason}",
            path.display()
        ))
    };
    let folder = path.parent().ok_or_else(|| unusable("have no folder"))?;
    private_fs::prepare_directory(folder)
        .with_context(|| format!("preparing {}", folder.display()))
        .map_err(Failure::Failed)?;
    let quoted = |value: &str| toml_edit::Value::from(value);
    let named = |path: &Path| {
        path.to_str().map(quoted).ok_or_else(|| {
            unusable(&format!(
                "can't name {}, which is not UTF-8",
                path.display()
            ))
        })
    };
    let mut settings = format!(
        "[stt]\nbackend = {}\nmodel = {}\nlanguage = {}\n",
        quoted(&engine.backend),
        named(&resolved.model)?,
        quoted(resolved.language.as_str()),
    );
    if LocalStt::named(&engine.backend) == Some(LocalStt::Parakeet) {
        settings.push_str(&format!("device = {}\n", quoted(resolved.device.name())));
    }
    if let Some(python) = &engine.python {
        settings.push_str(&format!("interpreter = {}\n", named(python)?));
    }
    if let Some(own_voice) = own_voice {
        settings.push_str(&format!(
            "\n[speaker]\nmodel = {}\nsegmentation_model = {}\nprofiles_dir = {}\n\n\
             [dictation]\nown_voice_only = true\n",
            named(&own_voice.speaker_model)?,
            named(&own_voice.segmentation_model)?,
            named(&own_voice.profiles_dir)?,
        ));
    }
    settings.push_str(&format!(
        "\n[dictation.vocabulary]\nenabled = false\n\n[history]\nenabled = {HISTORY_ENABLED}\n"
    ));
    private_fs::write_new(&path, settings.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
        .map_err(Failure::Failed)
}

/// Skipping an unreadable profile can change which speakers pass.
fn owner_ready(own_voice: &OwnVoice) -> Result<OwnVoiceIdentity, Failure> {
    let profiles = &own_voice.profiles_dir;
    let stored = read_enrolled(profiles).map_err(|error| {
        Failure::Usage(anyhow::anyhow!(
            "reading the enrolled voices in {}: {}",
            profiles.display(),
            error_chain(&error)
        ))
    })?;
    if let Some(error) = stored.unreadable.first() {
        return Err(Failure::Usage(anyhow::anyhow!(
            "an enrolled voice in {} is unreadable: {}",
            profiles.display(),
            error_chain(error)
        )));
    }
    if !stored
        .profiles
        .iter()
        .any(|profile| profile.role == Role::Owner)
    {
        return Err(Failure::Usage(anyhow::anyhow!(
            "{} holds no owner the speaker model can compare against",
            profiles.display()
        )));
    }
    let inspect = |path: &Path| {
        ModelIdentity::inspect(path)
            .with_context(|| format!("reading {}", path.display()))
            .map_err(Failure::Failed)
    };
    Ok(OwnVoiceIdentity {
        speaker_model: inspect(&own_voice.speaker_model)?,
        segmentation_model: inspect(&own_voice.segmentation_model)?,
        profiles: inspect(profiles)?,
    })
}

#[derive(Clone)]
struct Watched {
    clock: Uptime,
    guard: Guard,
    current: Arc<Mutex<Option<Attempts>>>,
}

impl Watched {
    fn set(&self, attempts: Option<Attempts>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = attempts;
    }

    fn current(&self) -> Option<Attempts> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DeliveryWatch for Watched {
    fn admit(&self, process: Option<u32>) -> Result<(), DeliveryError> {
        let attempts = self.current().ok_or(DeliveryError::TargetUnavailable)?;
        attempts.admit(process)?;
        (self.guard)(process)
    }

    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    fn record(&self, attempt: Attempt<'_>) {
        if let Some(attempts) = self.current() {
            attempts.record(attempt);
        }
    }
}

struct Hosted {
    session: DaemonSession,
    capture: HostedCapture,
    watched: Watched,
    request: DictationRequest,
}

impl Hosted {
    fn run(&self, trial: Trial<'_>, attempts: &Attempts) -> TimelineTrial {
        let clock = trial.clock;
        let (replay, pushed, cues) = trial.connect();
        let ready = cues.clone();
        let press = HostedPress::new(pushed, move || {
            drop(ready.send(Cue::Ready(clock.now_ns())));
        });
        if self.capture.push(press).is_err() {
            return trial.failed("an earlier trial's press still waits".to_owned());
        }
        self.watched.set(Some(attempts.clone()));
        let line = trial.measure(
            replay,
            || {
                let pressed_ns = clock.now_ns();
                drop(cues.send(Cue::Pressed(pressed_ns)));
                drop(cues);
                let started = self.session.request_dictation(self.request.clone(), |_| {});
                let ended_ns = clock.now_ns();
                // Withdraw an unclaimed press before joining replay or it waits for capture.
                drop(self.capture.withdraw());
                (pressed_ns, started, ended_ns)
            },
            outcome,
        );
        self.watched.set(None);
        line
    }
}

fn outcome(started: Result<DictationOutcome, ClientError>) -> TrialOutcome {
    match started {
        Ok(DictationOutcome::Completed(_)) => TrialOutcome::Heard,
        Ok(DictationOutcome::StopAccepted) => {
            TrialOutcome::Failed("the daemon took the Start as a stop of another press".to_owned())
        }
        Err(ClientError::Rpc(failure)) if failure.code == RpcErrorCode::NoSpeech => {
            TrialOutcome::NoSpeech
        }
        Err(error) => TrialOutcome::Failed(error_chain(&error)),
    }
}

#[test]
fn sandbox_settings_preserve_model_and_profile_paths() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = sandbox.path();
    let models = home.join("Mödel\x7f \"one\"\\two");
    let engine = Engine {
        backend: "parakeet".to_owned(),
        model: Some(models.join("speech")),
        device: Some(aria_bench_driver::Device::Cpu),
        language: None,
        python: None,
        agreement: None,
    };
    let resolved = crate::engine::resolve(&engine, home).unwrap();
    let voice = OwnVoice {
        speaker_model: models.join("speaker's model"),
        segmentation_model: models.join("segment\tmodel"),
        profiles_dir: home.join("profiles\n[history]\nenabled = true"),
    };

    write_settings(home, &engine, &resolved, Some(&voice)).unwrap();

    let settings = aria_settings::load(home).unwrap();
    assert_eq!(settings.stt.model.as_deref(), resolved.model.to_str());
    assert_eq!(settings.speaker.model, Some(voice.speaker_model));
    assert_eq!(
        settings.speaker.segmentation_model,
        Some(voice.segmentation_model)
    );
    assert_eq!(settings.speaker.profiles_dir, Some(voice.profiles_dir));
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use aria_bench_driver::{
        AttemptOutcome, Device, LatencyTrial, MarkKind, Origin, Output, Pacing, Runner, RunnerKind,
        read_latency_job, read_timeline_for, write_latency_job,
    };
    use aria_kit::primitives::cancel::CancelToken;
    use aria_kit::primitives::process::{Bounds, Capture, run};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const MODEL: &str = "ARIA_TEST_WHISPER_MODEL";
    const JOB: &str = "ARIA_BENCH_DAEMON_JOB";
    const SPEECH: &[u8] = include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav");

    fn refuse(_: Option<u32>) -> Result<(), DeliveryError> {
        Err(DeliveryError::ClipboardRejected)
    }

    // Run in a child process so the sandbox HOME cannot affect other tests.
    #[test]
    #[ignore = "requires ARIA_TEST_WHISPER_MODEL and real native inference"]
    fn a_daemon_block_marks_each_press_from_request_to_claim() {
        let model = PathBuf::from(std::env::var_os(MODEL).expect("set ARIA_TEST_WHISPER_MODEL"));
        let directory = tempfile::tempdir().unwrap();
        let sandbox = directory.path().join("home");
        std::fs::create_dir(&sandbox).unwrap();
        let audio = directory.path().join("speech.wav");
        crate::write_entry(&audio, SPEECH);
        let device = match aria_stt::whisper::gpu_backend() {
            Some(_) => Device::Gpu,
            None => Device::Cpu,
        };
        let job = LatencyJob::new(
            Depth::Pipeline {
                delivery: Delivery::Complete,
                application: None,
            },
            Engine {
                backend: "whisper".to_owned(),
                model: Some(model),
                device: Some(device),
                language: None,
                python: None,
                agreement: None,
            },
            Runner::Daemon {
                home: sandbox.clone(),
                own_voice: None,
            },
            Output::Clipboard,
            Pacing {
                origin: Origin::Press,
                release_delay_ms: 100,
                chunk_samples: 1_600,
            },
            vec![LatencyTrial {
                trial: 1,
                audio,
                padding_samples: 800,
            }],
            directory.path().join("timeline.jsonl"),
        )
        .unwrap();
        let path = directory.path().join("job.json");
        write_latency_job(&path, &job).unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "daemon::tests::hosted_block", "--ignored"])
            .env_clear()
            .env("HOME", &sandbox)
            .env(JOB, &path);
        let bounds = Bounds {
            timeout: Duration::from_secs(600),
            stdout: Capture::KeepTail(64 * 1024),
            stderr: Capture::KeepTail(64 * 1024),
        };

        let ended = run(&mut command, &[], bounds, &CancelToken::new()).unwrap();

        assert!(
            ended.status.success(),
            "{}{}",
            String::from_utf8_lossy(&ended.stdout),
            String::from_utf8_lossy(&ended.stderr)
        );
        let timeline = read_timeline_for(job.timeline(), [1]).unwrap();
        assert_eq!(timeline.header.runner, RunnerKind::Daemon);
        let [trial] = &timeline.trials[..] else {
            panic!("{:?}", timeline.trials);
        };
        let daemon: Vec<&_> = trial
            .marks
            .iter()
            .filter(|mark| {
                matches!(
                    mark.kind,
                    MarkKind::Requested
                        | MarkKind::Dispatched
                        | MarkKind::Running
                        | MarkKind::Claimed
                )
            })
            .collect();
        let kinds: Vec<&MarkKind> = daemon.iter().map(|mark| &mark.kind).collect();
        assert_eq!(
            kinds,
            [
                &MarkKind::Requested,
                &MarkKind::Dispatched,
                &MarkKind::Running,
                &MarkKind::Claimed
            ],
            "{trial:?}"
        );
        assert!(daemon[0].at_ns >= trial.origin_ns, "{trial:?}");
        assert!(daemon[3].at_ns <= trial.ready_ns.unwrap(), "{trial:?}");
        let [copy] = &trial.attempts[..] else {
            panic!("{:?}", trial.attempts);
        };
        assert!(
            matches!(&copy.outcome, AttemptOutcome::Refused(_)),
            "{copy:?}"
        );
        assert!(
            !copy.text.trim().is_empty(),
            "the watch saw the press's text"
        );
        assert!(
            matches!(trial.outcome, TrialOutcome::Failed(_)),
            "{trial:?}"
        );
    }

    #[test]
    #[ignore = "runs in a child process, which the test above starts"]
    fn hosted_block() {
        let job = read_latency_job(Path::new(&std::env::var_os(JOB).unwrap())).unwrap();
        let home = aria_kit::primitives::user_home::resolve().unwrap();
        let listen = |layer: MarkLayer| {
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
        };
        let bench = &b"barrier go 1 1\nbarrier sealed 1\n"[..];

        run_with(&job, &home, listen, bench, &mut Vec::new(), refuse).unwrap();
    }
}
