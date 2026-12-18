//! Latency trials through a daemon the driver hosts in the job's sandbox:
//! the replay, marks, attempts and barrier of a pipeline block, with each
//! press a Start sent over the daemon's own socket.

use std::convert::Infallible;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use aria_bench_driver::{
    Delivery, Depth, Engine, LatencyJob, LatencyTrial, ModelIdentity, Output, OwnVoice,
    OwnVoiceIdentity, Pacing, REPLAY_STALL, Runner, RunnerKind, TimelineClock, TimelineError,
    TimelineFile, TimelineHeader, TimelineTrial, TrialOutcome,
};
use aria_daemon::{
    ClientError, Daemon, DaemonLifetime, DaemonSession, DeliveryMode, DictationOutcome,
    DictationRequest, DictationRoute, HostedCapture, HostedPress, StopMode,
};
use aria_kit::audio::{Inputs, PushedFeed};
use aria_kit::primitives::error_chain;
use aria_kit::primitives::private_fs;
use aria_platform::delivery::DeliveryError;
use aria_platform::runtime::RuntimePaths;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{DictationOverrides, LocalStt};
use aria_voice::dictation::{Attempt, DeliveryWatch, ProjectChoice};
use aria_voice::speaker::{Role, read_enrolled};
use tracing::subscriber::SetGlobalDefaultError;

use crate::delivery::{Attempts, Barrier};
use crate::engine::{self, Resolved, StreamPlan};
use crate::latency::{
    copied_edits, field_delivery, output_mode, platform_delivery, replayed_trial, trial_input,
    unpressed,
};
use crate::marks::{MarkLayer, Marks};
use crate::replay::{Cue, Replay, Uptime};
use crate::run::Startup;
use crate::{Failure, Unsupported, build};

/// History stays off, so the sandbox keeps no dictated text. Daemon runs
/// don't time the history sink.
const HISTORY_ENABLED: bool = false;

/// Checks each effect a trial may have, beyond its target.
pub(crate) type Guard = fn(Option<u32>) -> Result<(), DeliveryError>;

/// Lets every effect on the trial's target through.
pub(crate) fn admit(_process: Option<u32>) -> Result<(), DeliveryError> {
    Ok(())
}

/// Hosts the daemon with `HOME` at the job's sandbox, then runs each trial
/// in step with the bench over `input` and `out`. A job naming the owner's
/// voice has the daemon pass only that voice. `guard` checks each delivery
/// effect the trial may have.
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
    let clock = Uptime::raw()?;
    let marks = Marks::default();
    listen(marks.layer(clock))
        .context("installing the mark layer")
        .map_err(Failure::Failed)?;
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
    match job.output() {
        Output::Field => {
            field_delivery(home)?;
        }
        Output::Clipboard => {
            platform_delivery(home)?;
        }
        Output::Memory => {
            return Err(Failure::Usage(anyhow::anyhow!(
                "a daemon block delivers through the platform, so it has no memory output"
            )));
        }
    };
    let output_mode = output_mode(job.output());
    let own_voice_identity = own_voice.map(owner_ready).transpose()?;
    let resolved = engine::resolve(job.engine(), home)?;
    let stream = engine::prepare(&resolved.config)
        .context("checking the model")
        .map_err(Failure::Failed)?
        .stream_plan();
    if delivery == Delivery::Streaming && stream.is_none() {
        return Err(Unsupported(format!(
            "{} hears whole recordings, so it can't stream delivery",
            job.engine().backend
        ))
        .into());
    }
    let failed = |error: TimelineError| Failure::Failed(error.into());
    let timeline = TimelineFile::create(job.timeline()).map_err(failed)?;
    write_settings(sandbox, job.engine(), &resolved, own_voice)?;
    // The daemon loads its storage key at startup even with history off.
    #[cfg(target_os = "macos")]
    aria_testkit::create_login_keychain(sandbox)
        .context("creating the sandbox's Keychain")
        .map_err(Failure::Failed)?;
    // Beside the sandbox a socket path can outgrow the system's limit.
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
    let model = ModelIdentity::inspect(&resolved.model)
        .context("reading the model's files")
        .map_err(Failure::Failed)?;
    let fingerprint = hashing.elapsed();
    let startup = Startup {
        load,
        warmup: Duration::ZERO,
        fingerprint,
        other: started.elapsed().saturating_sub(load + fingerprint),
    };

    let header = TimelineHeader {
        clock: TimelineClock::UptimeRaw,
        build: build::build(),
        runner: RunnerKind::Daemon,
        profile: build::profile().to_owned(),
        model,
        device: resolved.device,
        language: resolved.language.as_str().to_owned(),
        // The daemon writes for whichever app is in front at each press.
        writing: None,
        strategy: stream.map_or("none", StreamPlan::strategy).to_owned(),
        stride_ms: stream.map(StreamPlan::stride_ms),
        load_ms: startup.load_ms(),
        own_voice: own_voice_identity,
    };
    let mut timeline = timeline.start(&header).map_err(failed)?;
    let broken = |error| Failure::Failed(anyhow::Error::new(error));
    let mut barrier = Barrier::open(input, out)
        .context("barrier")
        .map_err(Failure::Failed)?;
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
        clock,
        marks,
        pacing: job.pacing(),
    };
    for trial in job.trials() {
        let pid = barrier.ready(out, trial.trial).map_err(broken)?;
        let attempts = Attempts::new(clock);
        let attempts = match job.output() {
            Output::Field => attempts.with_target(pid),
            Output::Memory | Output::Clipboard => attempts,
        };
        let mut line = hosted.run(trial, &attempts);
        line.attempts = attempts.take();
        if job.output() == Output::Clipboard {
            line.edits = copied_edits(&line.attempts);
        }
        timeline.push(&line).map_err(failed)?;
        barrier
            .posted(out, trial.trial, &job.output().final_text(&line.attempts))
            .map_err(broken)?;
        aria_bench_driver::progress::report(out, &trial.trial.to_string())
            .context("progress")
            .map_err(Failure::Failed)?;
    }
    timeline.finish().map_err(failed)?;
    drop(hosted);
    daemon
        .stop()
        .context("stopping the daemon")
        .map_err(Failure::Failed)?;
    Ok(startup)
}

/// The sandbox's settings: the job's engine, with history and project
/// vocabulary off, and with `own_voice` only the owner's voice passing.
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
    // A JSON string is a TOML basic string.
    let quoted = |value: &str| serde_json::Value::from(value).to_string();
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
    // Only parakeet takes a device setting; every other engine picks its own.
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

/// What `own_voice` names, once its enrolled voices hold a readable owner
/// the shipped speaker model can compare against. Every profile must read:
/// a voice the daemon skips would change whose words pass.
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

/// The trial whose attempts the daemon's delivery records. Between trials
/// there is none, and the watch refuses every effect.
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

/// The hosted daemon, as the trials reach it.
struct Hosted {
    session: DaemonSession,
    capture: HostedCapture,
    watched: Watched,
    request: DictationRequest,
    clock: Uptime,
    marks: Marks,
    pacing: Pacing,
}

impl Hosted {
    /// Sends one Start for `trial`, replaying its audio into the hosted
    /// press, with delivery recorded in `attempts`. The caller fills in
    /// what it delivered.
    fn run(&self, trial: &LatencyTrial, attempts: &Attempts) -> TimelineTrial {
        let clock = self.clock;
        let (input, schedule) = match trial_input(trial, self.pacing) {
            Ok(input) => input,
            Err(reason) => return unpressed(trial, clock, TrialOutcome::Rejected(reason)),
        };
        let (cues, cued) = mpsc::channel();
        let (capturing, captured) = mpsc::channel::<Infallible>();
        let (feed, fed) = mpsc::channel();
        let pushed = PushedFeed::new(Vec::new(), fed, REPLAY_STALL, move |_end| drop(capturing));
        let ready = cues.clone();
        // The replay thread outlives every press, so this fails only if it
        // panicked, which joining it reports.
        let press = HostedPress::new(pushed, move || {
            drop(ready.send(Cue::Ready(clock.now_ns())));
        });
        if self.capture.push(press).is_err() {
            return unpressed(
                trial,
                clock,
                TrialOutcome::Failed("an earlier trial's press still waits".to_owned()),
            );
        }
        let replay = Replay {
            input: &input,
            schedule,
            origin: self.pacing.origin,
            clock,
            cues: cued,
            capturing: captured,
            feed,
        };
        self.watched.set(Some(attempts.clone()));
        self.marks.start();
        let (pressed_ns, started, ended_ns, replayed) = thread::scope(|scope| {
            let replaying = scope.spawn(move || replay.run());
            let pressed_ns = clock.now_ns();
            drop(cues.send(Cue::Pressed(pressed_ns)));
            drop(cues);
            let started = self.session.request_dictation(self.request.clone(), |_| {});
            let ended_ns = clock.now_ns();
            // A Start that failed before capture leaves its press waiting,
            // and with it the only sender of the replay's ready cue.
            drop(self.capture.withdraw());
            let replayed = replaying
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (pressed_ns, started, ended_ns, replayed)
        });
        self.watched.set(None);
        let kept = self.marks.take();
        replayed_trial(
            trial,
            pressed_ns,
            ended_ns,
            replayed,
            kept,
            outcome(started),
        )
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

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::path::PathBuf;
    use std::process::Command;

    use aria_bench_driver::{
        AttemptOutcome, Device, LatencyTrial, MarkKind, Origin, Runner, read_latency_job,
        read_timeline_for, write_latency_job,
    };
    use aria_kit::primitives::cancel::CancelToken;
    use aria_kit::primitives::process::{Bounds, Capture, run};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const MODEL: &str = "ARIA_TEST_WHISPER_MODEL";
    const JOB: &str = "ARIA_BENCH_DAEMON_JOB";
    const SPEECH: &[u8] = include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav");

    /// Refuses each effect before it happens, so the press types nothing
    /// and leaves the clipboard alone.
    fn refuse(_: Option<u32>) -> Result<(), DeliveryError> {
        Err(DeliveryError::ClipboardRejected)
    }

    // The hosted daemon reads its home from HOME, which only a child process
    // can be given.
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
