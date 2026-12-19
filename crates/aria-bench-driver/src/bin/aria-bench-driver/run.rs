use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Context;
use aria_bench_driver::{
    Depth, ModelIdentity, Outcome, ReadoutError, ReadoutFile, ReadoutHeader, ReadoutLine,
    VocabularyFiles, read_job,
};
use aria_kit::primitives::error_chain;
use aria_voice::stt::{Language, Recognizer, TranscriptionError};

use crate::decode::Decoder;
use crate::engine::Prepared;
use crate::pipeline::{self, NameSource, PressPlan, Presser};
use crate::vocabulary::Vocabulary;
use crate::{Failure, Unsupported, build, engine, job_failure};

enum Runner {
    Decode(Decoder),
    Press(Box<Presser>),
}

impl Runner {
    fn run_entry(&mut self, audio: &Path, language: &Language) -> (String, Outcome) {
        if let Err(error) = aria_bench_driver::check_entry(audio) {
            return (String::new(), Outcome::Failed(error_chain(&error)));
        }
        match self {
            Self::Decode(decoder) => decoder.decode(audio, language),
            Self::Press(presser) => presser.press(audio),
        }
    }
}

pub(crate) struct Startup {
    pub(crate) load: Duration,
    pub(crate) warmup: Duration,
    pub(crate) fingerprint: Duration,
    pub(crate) other: Duration,
}

impl Startup {
    fn since(started: Instant, warmup: Warmup, fingerprint: Duration) -> Self {
        let total = started.elapsed();
        Self {
            load: warmup.load,
            warmup: warmup.warmup,
            fingerprint,
            other: total.saturating_sub(warmup.load + warmup.warmup + fingerprint),
        }
    }

    pub(crate) fn load_ms(&self) -> u64 {
        let total = self.load + self.warmup + self.fingerprint + self.other;
        u64::try_from(total.as_millis()).unwrap_or(u64::MAX)
    }

    pub(crate) fn report(&self) {
        eprintln!(
            "startup: load={}ms warmup={}ms fingerprint={}ms other={}ms",
            self.load.as_millis(),
            self.warmup.as_millis(),
            self.fingerprint.as_millis(),
            self.other.as_millis(),
        );
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Warmup {
    load: Duration,
    warmup: Duration,
}

fn load_recognizer(
    prepared: Prepared,
    language: &Language,
    load: impl FnOnce(Prepared) -> Result<Box<dyn Recognizer>, TranscriptionError>,
) -> Result<(Box<dyn Recognizer>, Warmup), Failure> {
    let loading = Instant::now();
    let recognizer = load(prepared)
        .context("loading the model")
        .map_err(Failure::Failed)?;
    let loaded = Instant::now();
    engine::warm_up(recognizer.as_ref(), language)
        .context("warming up the model")
        .map_err(Failure::Failed)?;
    let warmup = Warmup {
        load: loaded - loading,
        warmup: loaded.elapsed(),
    };
    Ok((recognizer, warmup))
}

pub(crate) fn finish_startup(
    started: Instant,
    warmup: Warmup,
    model: &Path,
    inspect: impl FnOnce(&Path) -> std::io::Result<ModelIdentity>,
) -> Result<(ModelIdentity, Startup), Failure> {
    let hashing = Instant::now();
    let identity = inspect(model)
        .context("reading the model's files")
        .map_err(Failure::Failed)?;
    Ok((identity, Startup::since(started, warmup, hashing.elapsed())))
}

pub(crate) fn load_pipeline(
    press: PressPlan<'_>,
    output: &Path,
    home: &Path,
    prepared: Prepared,
    language: &Language,
    load: impl FnOnce(Prepared) -> Result<Box<dyn Recognizer>, TranscriptionError>,
) -> Result<(Presser, Warmup), Failure> {
    let names = names(press.names, output, home)?;
    let stream = prepared.stream_plan().map(|plan| plan.stream);
    let (recognizer, warmup) = load_recognizer(prepared, language, load)?;
    let presser = Presser::load(
        recognizer,
        stream,
        language.clone(),
        press.delivery,
        press.cleanup,
        names,
        press.application,
    )
    .context("loading the speech detector")
    .map_err(Failure::Failed)?;
    Ok((presser, warmup))
}

fn names(
    files: Option<&VocabularyFiles>,
    output: &Path,
    home: &Path,
) -> Result<NameSource, Failure> {
    let Some(files) = files else {
        return Ok(NameSource::None);
    };
    let folder = output
        .parent()
        .context("the output has no folder")
        .map_err(Failure::Usage)?;
    Ok(NameSource::indexed(
        Vocabulary::start(files, folder, home)
            .context("loading the vocabulary")
            .map_err(Failure::Failed)?,
    ))
}

pub(crate) fn run(job: &Path, home: &Path) -> Result<(), Failure> {
    run_with(job, home, Prepared::load, ModelIdentity::inspect)?.report();
    Ok(())
}

/// The first progress deadline includes indexing, model warm-up and hashing.
fn run_with(
    job: &Path,
    home: &Path,
    load: impl FnOnce(Prepared) -> Result<Box<dyn Recognizer>, TranscriptionError>,
    inspect: impl FnOnce(&Path) -> std::io::Result<ModelIdentity>,
) -> Result<Startup, Failure> {
    let started = Instant::now();
    let job = read_job(job).map_err(job_failure)?;
    let (resolved, prepared) = engine::prepare_job(job.engine(), home)?;
    let stream = if *job.depth() == Depth::Stream {
        Some(
            prepared
                .stream_plan()
                .ok_or_else(|| Unsupported("this backend does not stream".to_owned()))?,
        )
    } else {
        None
    };
    let failed = |error: ReadoutError| Failure::Failed(error.into());
    let readout = ReadoutFile::create(job.readout()).map_err(failed)?;
    let (mut runner, warmup) = if let Some(press) = PressPlan::from_depth(job.depth()) {
        let (presser, warmup) = load_pipeline(
            press,
            job.readout(),
            home,
            prepared,
            &resolved.language,
            load,
        )?;
        (Runner::Press(Box::new(presser)), warmup)
    } else {
        let (recognizer, warmup) = load_recognizer(prepared, &resolved.language, load)?;
        let decoder = match stream {
            Some(plan) => Decoder::stream(recognizer, plan),
            None => Decoder::model(recognizer),
        };
        (Runner::Decode(decoder), warmup)
    };
    let (writing, stride_ms) = match &runner {
        Runner::Press(presser) => (Some(presser.writing()), Some(pipeline::stride_ms())),
        Runner::Decode(_) => (None, stream.map(|plan| plan.stride_ms())),
    };
    let (model, startup) = finish_startup(started, warmup, &resolved.model, inspect)?;

    let header = ReadoutHeader {
        build: build::build(job.engine().agreement),
        model,
        device: resolved.device,
        language: resolved.language.as_str().to_owned(),
        writing,
        stride_ms,
        load_ms: startup.load_ms(),
    };
    let mut readout = readout.start(&header).map_err(failed)?;
    let mut progress = std::io::stdout().lock();
    for (audio, id) in job.entries().iter().zip(job.ids()) {
        let (text, outcome) = runner.run_entry(audio, &resolved.language);
        readout
            .push(&ReadoutLine {
                id: id.to_owned(),
                text,
                outcome,
            })
            .map_err(failed)?;
        aria_bench_driver::progress::report(&mut progress, id)
            .context("progress")
            .map_err(Failure::Failed)?;
    }
    readout.finish().map_err(failed)?;
    Ok(startup)
}

#[cfg(test)]
mod tests {
    use aria_bench_driver::{Delivery, Device, Engine, Job, Writing, read_readout_for, write_job};
    use aria_kit::audio::canonical_samples;
    use aria_voice::dictation::Cleanup;

    use super::*;
    use crate::scripted::{Scripted, plan};
    use aria_bench_driver::LONGEST_ENTRY as LONGEST;

    fn wav(path: &Path, rate: u32, declared: u32, held: u32) {
        let data = declared * 2;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&rate.to_le_bytes());
        bytes.extend_from_slice(&(rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data.to_le_bytes());
        bytes.resize(bytes.len() + held as usize * 2, 0);
        crate::write_entry(path, bytes);
    }

    #[test]
    fn a_job_this_driver_cannot_run_is_refused_before_its_readout_is_claimed() {
        let directory = tempfile::tempdir().unwrap();
        let job = Job::new(
            Depth::Vocabulary {
                application: None,
                delivery: Delivery::Streaming,
                names: VocabularyFiles {
                    project: Some(directory.path().join("project")),
                    dictionary: None,
                },
            },
            Engine {
                backend: "parakeet".to_owned(),
                model: Some(directory.path().join("no-model")),
                device: None,
                language: None,
                python: Some(directory.path().join("python")),
                agreement: None,
            },
            vec![directory.path().join("a.wav")],
            directory.path().join("readout.jsonl"),
        )
        .unwrap();
        let path = directory.path().join("job.json");
        write_job(&path, &job).unwrap();

        let refused = run(&path, directory.path());

        assert!(matches!(refused, Err(Failure::Unsupported(_))));
        assert!(!directory.path().join("readout.jsonl.part").exists());
    }

    fn speech_job(
        directory: &Path,
        depth: Depth,
        agreement: Option<aria_bench_driver::AgreementProfile>,
    ) -> (Job, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let model = directory.join("model");
        std::fs::create_dir(&model).unwrap();
        std::fs::set_permissions(&model, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::write_entry(&model.join("vocab.txt"), "");
        let audio = directory.join("speech.wav");
        crate::write_entry(
            &audio,
            include_bytes!("../../../../aria-kit/tests/fixtures/speech.wav"),
        );
        let job = Job::new(
            depth,
            Engine {
                backend: "parakeet".to_owned(),
                model: Some(model),
                device: Some(Device::Cpu),
                language: None,
                python: None,
                agreement,
            },
            vec![audio],
            directory.join("readout.jsonl"),
        )
        .unwrap();
        let path = directory.join("job.json");
        write_job(&path, &job).unwrap();
        (job, path)
    }

    #[test]
    fn a_failed_stream_keeps_only_words_confirmed_by_the_requested_profile() {
        for (profile, expected) in [("200x2", "hello"), ("200x3", "")] {
            let directory = tempfile::tempdir().unwrap();
            let (job, path) = speech_job(
                directory.path(),
                Depth::Stream,
                Some(profile.parse().unwrap()),
            );
            let warmup_and_two_matches = 1 + 2;
            run_with(
                &path,
                directory.path(),
                |_| Ok(Scripted::failing_from("hello", warmup_and_two_matches)),
                ModelIdentity::inspect,
            )
            .unwrap();
            let readout = read_readout_for(job.readout(), job.ids()).unwrap();
            assert_eq!(readout.header.stride_ms, Some(200));
            assert!(readout.header.build.label.unwrap().ends_with(profile));
            assert!(matches!(readout.lines[0].outcome, Outcome::Failed(_)));
            assert_eq!(readout.lines[0].text, expected, "{profile}");
        }
    }

    #[test]
    fn the_load_time_covers_hashing_the_model() {
        let directory = tempfile::tempdir().unwrap();
        let (job, path) = speech_job(directory.path(), Depth::Model, None);

        let slow_hashing = |model: &Path| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            ModelIdentity::inspect(model)
        };

        let startup = run_with(
            &path,
            directory.path(),
            |_| Ok(Scripted::hearing("hi")),
            slow_hashing,
        )
        .unwrap();

        let readout = read_readout_for(job.readout(), job.ids()).unwrap();
        assert!(startup.fingerprint >= Duration::from_millis(50));
        let total = startup.load + startup.warmup + startup.fingerprint + startup.other;
        assert_eq!(u128::from(readout.header.load_ms), total.as_millis());
    }

    #[test]
    fn a_pipeline_job_writes_its_header_and_a_line_per_entry() {
        let directory = tempfile::tempdir().unwrap();
        let (job, path) = speech_job(
            directory.path(),
            Depth::Pipeline {
                application: Some("com.apple.Notes".into()),
                delivery: Delivery::Streaming,
            },
            None,
        );

        run_with(
            &path,
            directory.path(),
            |_| Ok(Scripted::hearing("read and forward slash or write")),
            ModelIdentity::inspect,
        )
        .unwrap();

        let readout = read_readout_for(job.readout(), job.ids()).unwrap();
        assert_eq!(readout.header.writing, Some(Writing::Prose));
        assert_eq!(readout.header.stride_ms, Some(100));
        assert_eq!(readout.lines.len(), 1);
        assert_eq!(readout.lines[0].text, "read and/or write");
        assert_eq!(readout.lines[0].outcome, Outcome::Heard);
    }

    #[test]
    fn an_entry_the_check_refuses_fails_alike_at_every_depth() {
        let directory = tempfile::tempdir().unwrap();
        let long = directory.path().join("long.wav");
        let past = u32::try_from(canonical_samples(LONGEST)).unwrap() + 16_000;
        wav(&long, 16_000, past, 0);
        let slow = directory.path().join("slow.wav");
        wav(&slow, 8_000, 8_000, 8_000);
        let plan = plan();
        let mut runners = [
            Runner::Decode(Decoder::model(Scripted::hearing("hello"))),
            Runner::Decode(Decoder::stream(Scripted::hearing("hello"), plan)),
            Runner::Press(Box::new(
                Presser::load(
                    Scripted::hearing("hello"),
                    Some(plan.stream),
                    Language::Automatic,
                    Delivery::Streaming,
                    Cleanup::default(),
                    NameSource::None,
                    None,
                )
                .unwrap(),
            )),
        ];

        for runner in &mut runners {
            let too_long = runner.run_entry(&long, &Language::Automatic);
            let off_rate = runner.run_entry(&slow, &Language::Automatic);

            assert!(
                matches!(&too_long, (text, Outcome::Failed(why)) if text.is_empty() && why.contains("longer than")),
                "{too_long:?}"
            );
            assert!(
                matches!(&off_rate, (text, Outcome::Failed(why)) if text.is_empty() && why.contains("16 kHz mono")),
                "{off_rate:?}"
            );
        }
    }
}
