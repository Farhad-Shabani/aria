use std::convert::Infallible;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::Instant;

use anyhow::Context;
use aria_bench_driver::{
    AttemptOutcome, Delivery, LatencyJob, LatencyTrial, ModelIdentity, Output, OutputEdit, Pacing,
    REPLAY_STALL, Runner, RunnerKind, TimelineAttempt, TimelineClock, TimelineError, TimelineFile,
    TimelineHeader, TimelineTrial, TrialOutcome, read_latency_job,
};
use aria_kit::audio::{PushedCapture, PushedFeed, pcm16_from_f32, read_wav};
use aria_kit::primitives::error_chain;
use aria_kit::voice_activity::SileroVad;
use aria_platform::delivery::{DeliveryFactory, OutputMode, TextDelivery};
use aria_settings::config::DEFAULT_DELIVERY_TIMEOUT;
use aria_voice::dictation::{Cursor, PressAudio};
use aria_voice::stt::{Recognizer, TranscriptionError};
use tracing::subscriber::SetGlobalDefaultError;
use tracing_subscriber::layer::SubscriberExt;

use crate::delivery::{Attempts, Barrier};
use crate::engine::{Prepared, StreamPlan};
use crate::marks::{Kept, MarkLayer, Marks};
use crate::pipeline::{PressPlan, Presser, Typing, outcome};
use crate::replay::{Cue, Input, PacedCapture, Replay, Replayed, Schedule, Uptime};
use crate::run::{Startup, finish_startup, load_recognizer, names};
use crate::{Failure, Unsupported, build, daemon, engine, job_failure};
use aria_bench_driver::LONGEST_ENTRY as LONGEST;

pub(crate) fn run(job: &Path, home: &Path) -> Result<(), Failure> {
    let job = read_latency_job(job).map_err(job_failure)?;
    let listen = |layer: MarkLayer| {
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
    };
    let startup = match job.runner() {
        Runner::Pipeline => run_with(&job, home, listen, Prepared::load, ModelIdentity::inspect)?,
        Runner::Daemon { .. } => daemon::run_with(
            &job,
            home,
            listen,
            std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
            daemon::admit,
        )?,
    };
    startup.report();
    Ok(())
}

/// `listen` installs the layer that keeps the product's marks.
fn run_with(
    job: &LatencyJob,
    home: &Path,
    listen: impl FnOnce(MarkLayer) -> Result<(), SetGlobalDefaultError>,
    load: impl FnOnce(Prepared) -> Result<Box<dyn Recognizer>, TranscriptionError>,
    inspect: impl FnOnce(&Path) -> std::io::Result<ModelIdentity>,
) -> Result<Startup, Failure> {
    let started = Instant::now();
    let clock = Uptime::raw()?;
    let marks = Marks::default();
    listen(marks.layer(clock))
        .context("installing the mark layer")
        .map_err(Failure::Failed)?;
    let press = PressPlan::from_depth(job.depth()).ok_or_else(|| {
        Unsupported(format!(
            "this driver times no {} depth yet",
            job.depth().name()
        ))
    })?;
    let platform = match job.output() {
        Output::Memory => None,
        Output::Field => Some(field_delivery(home)?),
        Output::Clipboard => Some(platform_delivery(home)?),
    };
    let resolved = engine::resolve(job.engine(), home)?;
    let prepared = engine::prepare(&resolved.config)
        .context("checking the model")
        .map_err(Failure::Failed)?;
    let stream = prepared.stream_plan();
    if press.delivery == Delivery::Streaming && stream.is_none() {
        return Err(Unsupported(format!(
            "{} hears whole recordings, so it can't stream delivery",
            job.engine().backend
        ))
        .into());
    }
    let failed = |error: TimelineError| Failure::Failed(error.into());
    let timeline = TimelineFile::create(job.timeline()).map_err(failed)?;
    let names = names(press.names, job.timeline(), home)?;
    let (recognizer, warmup) = load_recognizer(prepared, &resolved.language, load)?;
    let presser = Presser::load(
        recognizer,
        stream.map(|plan| plan.stream),
        resolved.language.clone(),
        press.delivery,
        press.cleanup,
        names,
        job.depth().application(),
    )
    .context("loading the speech detector")
    .map_err(Failure::Failed)?
    .with_output(output_mode(job.output()));
    let vad = SileroVad::load()
        .context("loading the capture's speech detector")
        .map_err(Failure::Failed)?;
    let (model, startup) = finish_startup(started, warmup, &resolved.model, inspect)?;

    let header = TimelineHeader {
        clock: TimelineClock::UptimeRaw,
        build: build::build(),
        runner: RunnerKind::Pipeline,
        profile: build::profile().to_owned(),
        model,
        device: resolved.device,
        language: resolved.language.as_str().to_owned(),
        writing: Some(presser.writing()),
        strategy: stream.map_or("none", StreamPlan::strategy).to_owned(),
        stride_ms: stream.map(StreamPlan::stride_ms),
        load_ms: startup.load_ms(),
        own_voice: None,
    };
    let mut timeline = timeline.start(&header).map_err(failed)?;
    let mut progress = std::io::stdout().lock();
    let mut platform = match platform {
        Some(factory) => Some((
            factory,
            Barrier::open(std::io::stdin().lock(), &mut progress)
                .context("barrier")
                .map_err(Failure::Failed)?,
        )),
        None => None,
    };
    let mut trials = Trials {
        presser,
        capture: Arc::new(PushedCapture::new(LONGEST, vad)),
        clock,
        marks,
        pacing: job.pacing(),
    };
    let broken = |error| Failure::Failed(anyhow::Error::new(error));
    for trial in job.trials() {
        let mut line = match &mut platform {
            None => trials.run(trial, TrialOutput::Memory),
            Some((factory, barrier)) => {
                let pid = barrier.ready(&mut progress, trial.trial).map_err(broken)?;
                let target = (job.output() == Output::Field).then_some(pid);
                trials.run(trial, TrialOutput::Platform { factory, target })
            }
        };
        if job.output() == Output::Clipboard {
            line.edits = copied_edits(&line.attempts);
        }
        timeline.push(&line).map_err(failed)?;
        if let Some((_, barrier)) = &mut platform {
            barrier
                .posted(
                    &mut progress,
                    trial.trial,
                    &job.output().final_text(&line.attempts),
                )
                .map_err(broken)?;
        }
        aria_bench_driver::progress::report(&mut progress, &trial.trial.to_string())
            .context("progress")
            .map_err(Failure::Failed)?;
    }
    timeline.finish().map_err(failed)?;
    Ok(startup)
}

/// How the product delivers to `output`, which it reaches through the
/// platform unless it is memory.
pub(crate) fn output_mode(output: Output) -> OutputMode {
    match output {
        Output::Memory | Output::Field => OutputMode::Insert,
        Output::Clipboard => OutputMode::Copy,
    }
}

/// Each copy as the edit it made to the pasteboard, which it replaced
/// whole, at the moment the write returned.
pub(crate) fn copied_edits(attempts: &[TimelineAttempt]) -> Vec<OutputEdit> {
    let mut held = 0;
    attempts
        .iter()
        .filter(|attempt| attempt.outcome == AttemptOutcome::Copied)
        .map(|attempt| {
            let replaced = 0..held;
            held = attempt.text.encode_utf16().count();
            OutputEdit {
                at_ns: attempt.end_ns,
                replaced,
                inserted: attempt.text.clone(),
            }
        })
        .collect()
}

/// Field delivery needs the platform's permission to post keys, so a driver
/// without it refuses the job before claiming its timeline.
pub(crate) fn field_delivery(home: &Path) -> Result<DeliveryFactory, Unsupported> {
    #[cfg(target_os = "macos")]
    if !aria_platform::accessibility::Trust::in_process().is_trusted() {
        return Err(Unsupported(
            "field delivery needs Accessibility permission, which macOS grants to the terminal \
             app that runs aria-bench, letting every command in it post keystrokes to other \
             apps: turn it on for that terminal in System Settings > Privacy & Security > \
             Accessibility, and off again after the run"
                .to_owned(),
        ));
    }
    platform_delivery(home)
}

/// The platform's delivery, refused before the timeline is claimed when this
/// machine has none.
pub(crate) fn platform_delivery(home: &Path) -> Result<DeliveryFactory, Unsupported> {
    let factory = DeliveryFactory::detect(home);
    factory
        .create(DEFAULT_DELIVERY_TIMEOUT)
        .map_err(|error| Unsupported(format!("platform delivery is unavailable: {error}")))?;
    Ok(factory)
}

/// Where one trial's text goes.
enum TrialOutput<'f> {
    Memory,
    /// The platform's delivery, typing only into process `target` when it
    /// names one, as a field trial does.
    Platform {
        factory: &'f DeliveryFactory,
        target: Option<u32>,
    },
}

struct Trials {
    presser: Presser,
    capture: Arc<PushedCapture<SileroVad>>,
    clock: Uptime,
    marks: Marks,
    pacing: Pacing,
}

impl Trials {
    fn run(&mut self, trial: &LatencyTrial, output: TrialOutput<'_>) -> TimelineTrial {
        let (input, schedule) = match trial_input(trial, self.pacing) {
            Ok(input) => input,
            Err(reason) => return unpressed(trial, self.clock, TrialOutcome::Rejected(reason)),
        };
        let clock = self.clock;
        let attempts = Attempts::new(clock);
        let mut line = match output {
            TrialOutput::Memory => {
                let typed = Arc::new(Mutex::new(Typed::default()));
                let typing = {
                    let typed = Arc::clone(&typed);
                    Typing(move |text: &str| {
                        let at_ns = clock.now_ns();
                        typed
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push(at_ns, text);
                    })
                };
                let cursor = Cursor::new(typing).with_watch(Arc::new(attempts.clone()));
                let mut line = self.replay(trial, &input, schedule, cursor);
                line.edits =
                    std::mem::take(&mut typed.lock().unwrap_or_else(PoisonError::into_inner).edits);
                line
            }
            TrialOutput::Platform { factory, target } => {
                let platform = match factory.create(DEFAULT_DELIVERY_TIMEOUT) {
                    Ok(platform) => platform,
                    Err(error) => {
                        return unpressed(trial, clock, TrialOutcome::Failed(error_chain(&error)));
                    }
                };
                let attempts = match target {
                    Some(pid) => attempts.clone().with_target(pid),
                    None => attempts.clone(),
                };
                let cursor = Cursor::new(platform).with_watch(Arc::new(attempts));
                self.replay(trial, &input, schedule, cursor)
            }
        };
        line.attempts = attempts.take();
        line
    }

    /// Runs the press into `cursor`. The caller fills in what it delivered.
    fn replay<D: TextDelivery>(
        &mut self,
        trial: &LatencyTrial,
        input: &Input,
        schedule: Schedule,
        cursor: Cursor<D>,
    ) -> TimelineTrial {
        let clock = self.clock;
        let (cues, cued) = mpsc::channel();
        let (capturing, captured) = mpsc::channel::<Infallible>();
        let (feed, fed) = mpsc::channel();
        let pushed = PushedFeed::new(Vec::new(), fed, REPLAY_STALL, move |_end| drop(capturing));
        let capture = PacedCapture::new(Arc::clone(&self.capture), clock, cues.clone());
        let replay = Replay {
            input,
            schedule,
            origin: self.pacing.origin,
            clock,
            cues: cued,
            capturing: captured,
            feed,
        };
        let presser = &mut self.presser;
        self.marks.start();
        let (pressed_ns, executed, ended_ns, replayed) = thread::scope(|scope| {
            let replaying = scope.spawn(move || replay.run());
            let (pressed_ns, executed) =
                presser.execute(capture, cursor, PressAudio::Pushed(pushed), move || {
                    let pressed_ns = clock.now_ns();
                    // Joining the replay thread reports why it stopped listening.
                    drop(cues.send(Cue::Pressed(pressed_ns)));
                    pressed_ns
                });
            let ended_ns = clock.now_ns();
            let replayed = replaying
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            (pressed_ns, executed, ended_ns, replayed)
        });
        let kept = self.marks.take();
        replayed_trial(
            trial,
            pressed_ns,
            ended_ns,
            replayed,
            kept,
            outcome(executed).into(),
        )
    }
}

/// A trial the driver never pressed, ending as `outcome`.
pub(crate) fn unpressed(
    trial: &LatencyTrial,
    clock: Uptime,
    outcome: TrialOutcome,
) -> TimelineTrial {
    let now_ns = clock.now_ns();
    TimelineTrial {
        trial: trial.trial,
        origin_ns: now_ns,
        padding_samples: trial.padding_samples,
        ready_ns: None,
        release_ns: None,
        ended_ns: now_ns,
        late_ns: 0,
        chunks: 0,
        chunk_sends: Vec::new(),
        outcome,
        edits: Vec::new(),
        attempts: Vec::new(),
        marks: Vec::new(),
        marks_dropped: 0,
    }
}

/// The trial's input and schedule, or why the driver rejects them.
pub(crate) fn trial_input(
    trial: &LatencyTrial,
    pacing: Pacing,
) -> Result<(Input, Schedule), String> {
    aria_bench_driver::check_entry(&trial.audio).map_err(|error| error_chain(&error))?;
    let clip = read_wav(&trial.audio).map_err(|error| error_chain(&error))?;
    let samples = clip.samples();
    if !pacing.fits(trial.padding_samples, samples.len() as u64) {
        return Err(format!(
            "the padded audio and release delay run longer than {}s",
            LONGEST.as_secs()
        ));
    }
    let audio = samples.iter().copied().map(pcm16_from_f32).collect();
    let input = Input::new(trial.padding_samples, audio);
    let schedule = Schedule::new(pacing, input.end());
    Ok((input, schedule))
}

/// A pressed trial, from what its replay did and the marks it kept. The
/// caller fills in what it delivered.
pub(crate) fn replayed_trial(
    trial: &LatencyTrial,
    pressed_ns: u64,
    ended_ns: u64,
    replayed: Replayed,
    kept: Kept,
    outcome: TrialOutcome,
) -> TimelineTrial {
    TimelineTrial {
        trial: trial.trial,
        origin_ns: replayed.start.map_or(pressed_ns, |start| start.origin_ns),
        padding_samples: trial.padding_samples,
        ready_ns: replayed.start.map(|start| start.ready_ns),
        release_ns: replayed.release_ns,
        ended_ns,
        late_ns: replayed.late_ns,
        chunks: replayed.chunks,
        chunk_sends: replayed.sends,
        outcome,
        edits: Vec::new(),
        attempts: Vec::new(),
        marks: kept.marks,
        marks_dropped: kept.dropped,
    }
}

/// Memory delivery appends each insertion at the end of what it typed.
#[derive(Default)]
struct Typed {
    edits: Vec<OutputEdit>,
    /// UTF-16 units typed so far.
    units: usize,
}

impl Typed {
    fn push(&mut self, at_ns: u64, text: &str) {
        let start = self.units;
        self.units += text.encode_utf16().count();
        self.edits.push(OutputEdit {
            at_ns,
            replaced: start..start,
            inserted: text.to_owned(),
        });
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use aria_bench_driver::{
        AttemptOutcome, Depth, Device, Engine, MarkKind, Origin, Timeline, read_timeline_for,
    };
    use aria_kit::audio::canonical_samples;

    use super::*;

    const SAID: &str = "open aria dash kit now";
    const SPEECH: &[u8] = include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav");
    const SPEECH_SAMPLES: u64 = 32_000;

    /// Runs a memory latency job of `trials` against a recognizer that hears
    /// `SAID`, keeping no marks, and reads back its timeline.
    fn timeline_of(directory: &Path, trials: Vec<LatencyTrial>) -> Timeline {
        timeline_with(directory, trials, |_| Ok(()))
    }

    fn timeline_with(
        directory: &Path,
        trials: Vec<LatencyTrial>,
        listen: impl FnOnce(MarkLayer) -> Result<(), SetGlobalDefaultError>,
    ) -> Timeline {
        use std::os::unix::fs::PermissionsExt;

        let model = directory.join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::set_permissions(&model, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::write_entry(&model.join("vocab.txt"), "");
        let pacing = Pacing {
            origin: Origin::Press,
            release_delay_ms: 100,
            chunk_samples: 1_600,
        };
        let numbers: Vec<u64> = trials.iter().map(|trial| trial.trial).collect();
        let job = LatencyJob::new(
            Depth::Pipeline {
                delivery: Delivery::Streaming,
                application: None,
            },
            Engine {
                backend: "parakeet".to_owned(),
                model: Some(model),
                device: Some(Device::Cpu),
                language: None,
                python: None,
            },
            Runner::Pipeline,
            Output::Memory,
            pacing,
            trials,
            directory.join("timeline.jsonl"),
        )
        .unwrap();
        run_with(
            &job,
            directory,
            listen,
            |_| Ok(crate::scripted::Scripted::hearing(SAID)),
            ModelIdentity::inspect,
        )
        .unwrap();

        read_timeline_for(job.timeline(), numbers).unwrap()
    }

    #[test]
    fn a_latency_job_times_what_memory_delivery_typed() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("speech.wav");
        crate::write_entry(&audio, SPEECH);

        let timeline = timeline_of(
            directory.path(),
            vec![LatencyTrial {
                trial: 4,
                audio,
                padding_samples: 800,
            }],
        );

        assert_eq!(timeline.header.clock, TimelineClock::UptimeRaw);
        assert_eq!(timeline.header.profile, build::profile());
        assert_eq!(timeline.header.strategy, "agreement");
        let [trial] = &timeline.trials[..] else {
            panic!("{:?}", timeline.trials);
        };
        assert_eq!(trial.outcome, TrialOutcome::Heard);
        assert_eq!(
            trial
                .edits
                .iter()
                .map(|edit| edit.inserted.as_str())
                .collect::<String>(),
            SAID
        );
        let ready_ns = trial.ready_ns.unwrap();
        assert!(ready_ns >= trial.origin_ns, "{trial:?}");
        assert!(!trial.edits.is_empty());
        assert!(trial.edits.is_sorted_by_key(|edit| edit.at_ns), "{trial:?}");
        assert!(trial.edits[0].at_ns >= ready_ns, "{trial:?}");
        let release = 800 + SPEECH_SAMPLES + 100 * 16;
        let last_due_ns = trial.origin_ns + release * 62_500;
        assert!(trial.release_ns.unwrap() >= last_due_ns, "{trial:?}");
        assert!(trial.ended_ns >= trial.release_ns.unwrap(), "{trial:?}");
        assert_eq!(trial.chunks, release.div_ceil(1_600));
        assert_eq!(trial.chunk_sends.last().map(|send| send.end), Some(release));
        assert!(
            trial
                .attempts
                .iter()
                .all(|attempt| attempt.outcome == AttemptOutcome::Inserted),
            "{trial:?}"
        );
        assert_eq!(Output::Memory.final_text(&trial.attempts), SAID);
    }

    const LAYOUT_TRIAL: &str = "ARIA_BENCH_LAYOUT_TRIAL";

    // With one dispatcher registered, tracing asks the thread that first
    // reaches a callsite whether to keep it. A concurrent test without a
    // subscriber would turn the marks off for a subscriber scoped to this
    // thread, so a child installs the layer globally, as the driver does.
    #[test]
    fn an_inserted_attempt_carries_the_layout_the_product_marked_for_it() {
        use std::time::Duration;

        use aria_kit::primitives::cancel::CancelToken;
        use aria_kit::primitives::process::{Bounds, Capture, run};

        let directory = tempfile::tempdir().unwrap();
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "latency::tests::layout_trial", "--ignored"])
            .env(LAYOUT_TRIAL, directory.path());
        let bounds = Bounds {
            timeout: Duration::from_secs(120),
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
        let timeline = read_timeline_for(&directory.path().join("timeline.jsonl"), [4]).unwrap();
        let [trial] = &timeline.trials[..] else {
            panic!("{:?}", timeline.trials);
        };
        assert_eq!(trial.marks_dropped, 0);
        assert_eq!(Output::Memory.final_text(&trial.attempts), SAID);
        let mut placed = Vec::new();
        for attempt in &trial.attempts {
            assert_eq!(attempt.outcome, AttemptOutcome::Inserted);
            let layout = attempt.layout.as_deref().expect("the cursor marked it");
            let pieces: Vec<&str> = layout
                .iter()
                .map(|placed| &attempt.text[placed.bytes.clone()])
                .collect();
            assert_eq!(pieces.join(" "), attempt.text.trim_start(), "{attempt:?}");
            placed.extend(layout.iter().map(|placed| placed.piece));
        }
        let sunk: Vec<u64> = trial
            .marks
            .iter()
            .filter_map(|mark| match mark.kind {
                MarkKind::Sink { piece, .. } => Some(piece),
                _ => None,
            })
            .collect();
        assert!(!placed.is_empty());
        assert_eq!(placed, sunk);
    }

    #[test]
    #[ignore = "runs in a child process, which the test above starts"]
    fn layout_trial() {
        let directory = std::path::PathBuf::from(std::env::var_os(LAYOUT_TRIAL).unwrap());
        let audio = directory.join("speech.wav");
        crate::write_entry(&audio, SPEECH);
        let trials = vec![LatencyTrial {
            trial: 4,
            audio,
            padding_samples: 800,
        }];

        timeline_with(&directory, trials, |layer| {
            tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
        });
    }

    #[test]
    fn a_streaming_job_for_an_engine_that_cannot_stream_is_refused_before_its_timeline() {
        use std::os::unix::fs::PermissionsExt;

        use aria_settings::config::backend::PARAKEET_MLX;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let private = |path: &Path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        let interpreter = root.join("python");
        crate::write_entry(&interpreter, "#!/bin/sh\nexit 1\n");
        private(&interpreter);
        let model = root.join("checkpoint");
        std::fs::create_dir(&model).unwrap();
        private(&model);
        crate::write_entry(&model.join("config.json"), "{}");
        crate::write_entry(&model.join("model.safetensors"), "weights");
        let audio = root.join("speech.wav");
        crate::write_entry(&audio, SPEECH);
        let job = LatencyJob::new(
            Depth::Pipeline {
                delivery: Delivery::Streaming,
                application: None,
            },
            Engine {
                backend: PARAKEET_MLX.to_owned(),
                model: Some(model),
                device: None,
                language: None,
                python: Some(interpreter),
            },
            Runner::Pipeline,
            Output::Memory,
            Pacing {
                origin: Origin::Press,
                release_delay_ms: 100,
                chunk_samples: 1_600,
            },
            vec![LatencyTrial {
                trial: 1,
                audio,
                padding_samples: 0,
            }],
            root.join("timeline.jsonl"),
        )
        .unwrap();
        let refused = run_with(
            &job,
            root,
            |_| Ok(()),
            |_| panic!("a refused job loads no model"),
            ModelIdentity::inspect,
        );

        assert!(
            matches!(refused, Err(Failure::Unsupported(_))),
            "{:?}",
            refused.err()
        );
        let claimed: Vec<_> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().starts_with("timeline"))
            .collect();
        assert!(claimed.is_empty(), "{claimed:?}");
    }

    #[test]
    fn input_the_driver_cannot_replay_is_rejected_not_failed() {
        let directory = tempfile::tempdir().unwrap();
        let audio = directory.path().join("speech.wav");
        crate::write_entry(&audio, SPEECH);
        let garbled = directory.path().join("garbled.wav");
        crate::write_entry(&garbled, b"RIFF");
        let longest = canonical_samples(LONGEST);

        let timeline = timeline_of(
            directory.path(),
            vec![
                LatencyTrial {
                    trial: 1,
                    audio: garbled,
                    padding_samples: 0,
                },
                LatencyTrial {
                    trial: 2,
                    audio,
                    padding_samples: longest - SPEECH_SAMPLES,
                },
            ],
        );

        for trial in &timeline.trials {
            assert!(
                matches!(&trial.outcome, TrialOutcome::Rejected(_)),
                "{trial:?}"
            );
            assert!(trial.attempts.is_empty(), "{trial:?}");
        }
    }
}
