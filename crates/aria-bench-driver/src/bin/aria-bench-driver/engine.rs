use std::path::{Path, PathBuf};

use anyhow::Context;
use aria_bench_driver::{Device, Engine};
use aria_kit::audio::{CANONICAL_SAMPLE_RATE, canonical_duration};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::validate_model_directory;
use aria_settings::config::{backend::PARAKEET_MLX, model_location};
use aria_settings::{LocalStt, Settings};
use aria_stt::{EngineConfig, nemotron, whisper};
use aria_voice::config::{SttConfig, SttDevice};
use aria_voice::stt::{Language, Recognizer, Stream, TranscriptionError};

use crate::{Failure, Unsupported};

pub(crate) struct Resolved {
    pub(crate) config: SttConfig,
    pub(crate) model: PathBuf,
    pub(crate) device: Device,
    pub(crate) language: Language,
}

pub(crate) fn prepare_job(engine: &Engine, home: &Path) -> Result<(Resolved, Prepared), Failure> {
    let resolved = resolve(engine, home)?;
    let config = checked_config(&resolved.config)
        .context("checking the model")
        .map_err(Failure::Failed)?;
    let mut stream = config.stream();
    if let Some(profile) = engine.agreement {
        let Some(Stream::Agreement { cadence, .. }) = &mut stream else {
            return Err(
                Unsupported(format!("{} does not stream by agreement", engine.backend)).into(),
            );
        };
        *cadence = profile.apply(*cadence).ok_or_else(|| {
            Failure::Usage(anyhow::anyhow!("invalid agreement {profile}: use 2 or more predictions and a positive stride shorter than the model's buffer"))
        })?;
    }
    let plan = stream.map(|stream| StreamPlan {
        stream,
        stride: match stream {
            Stream::Agreement { cadence, .. } => cadence.stride_samples(),
            Stream::Native => nemotron::CHUNK_SAMPLES,
        },
    });
    Ok((resolved, Prepared { config, plan }))
}

pub(crate) fn resolve(engine: &Engine, home: &Path) -> Result<Resolved, Unsupported> {
    let language = match &engine.language {
        Some(code) => code
            .parse()
            .map_err(|_| Unsupported(format!("language {code} is not a language code")))?,
        None => Settings::default().stt_language,
    };
    if engine.backend == PARAKEET_MLX {
        if !cfg!(target_os = "macos") {
            return Err(Unsupported("parakeet-mlx needs macOS".to_owned()));
        }
        let interpreter = engine
            .python
            .clone()
            .ok_or_else(|| Unsupported("parakeet-mlx needs --python".to_owned()))?;
        let model = model_location(engine.model.as_deref(), PARAKEET_MLX, home);
        let config = SttConfig::ParakeetMlx {
            model: model
                .to_str()
                .ok_or_else(|| Unsupported("parakeet-mlx needs a UTF-8 model path".to_owned()))?
                .to_owned(),
            interpreter,
        };
        return Ok(Resolved {
            config,
            model,
            device: own_device(engine, Device::Gpu)?,
            language,
        });
    }
    if engine.python.is_some() {
        return Err(Unsupported("only parakeet-mlx takes --python".to_owned()));
    }
    let local = LocalStt::named(&engine.backend).ok_or_else(|| {
        Unsupported(format!(
            "backend {} is not one this driver runs",
            engine.backend
        ))
    })?;
    let device = match local {
        LocalStt::Parakeet => parakeet_device(engine.device)?,
        LocalStt::Whisper => own_device(
            engine,
            match whisper::gpu_backend() {
                Some(_) => Device::Gpu,
                None => Device::Cpu,
            },
        )?,
        LocalStt::WhisperCandle | LocalStt::Moonshine | LocalStt::Nemotron => {
            own_device(engine, Device::Cpu)?
        }
    };
    let stt_device = match device {
        Device::Cpu => SttDevice::Cpu,
        Device::Gpu => SttDevice::Gpu,
    };
    let config = SttConfig::local(local, engine.model.as_deref(), stt_device, home);
    let Some(model) = config.clone().model_path() else {
        unreachable!("every local engine reads its model from a path");
    };
    Ok(Resolved {
        model,
        config,
        device,
        language,
    })
}

fn parakeet_device(asked: Option<Device>) -> Result<Device, Unsupported> {
    let supported = SttDevice::Gpu.is_supported();
    match asked {
        None | Some(Device::Gpu) if supported => Ok(Device::Gpu),
        None | Some(Device::Cpu) => Ok(Device::Cpu),
        Some(Device::Gpu) => Err(Unsupported("this build runs parakeet on no GPU".to_owned())),
    }
}

fn own_device(engine: &Engine, own: Device) -> Result<Device, Unsupported> {
    match engine.device {
        Some(asked) if asked != own => Err(Unsupported(format!(
            "{} runs on the {own:?} here and picks its own device",
            engine.backend
        ))),
        Some(_) | None => Ok(own),
    }
}

#[derive(Clone, Copy)]
pub(crate) struct StreamPlan {
    pub(crate) stream: Stream,
    pub(crate) stride: usize,
}

impl StreamPlan {
    pub(crate) fn stride_ms(self) -> u32 {
        let samples = u64::try_from(self.stride).unwrap_or(u64::MAX);
        u32::try_from(canonical_duration(samples).as_millis()).unwrap_or(u32::MAX)
    }

    #[cfg(feature = "latency-bench")]
    pub(crate) const fn strategy(self) -> &'static str {
        match self.stream {
            Stream::Agreement { .. } => "agreement",
            Stream::Native => "native",
        }
    }
}

pub(crate) struct Prepared {
    config: EngineConfig,
    plan: Option<StreamPlan>,
}

fn checked_config(config: &SttConfig) -> Result<EngineConfig, TranscriptionError> {
    if let SttConfig::ParakeetMlx { model, .. } = config {
        // The sidecar treats a missing folder as a remote repository.
        validate_model_directory(
            model.into(),
            PARAKEET_MLX,
            &["config.json", "model.safetensors"],
        )?;
    }
    let config = EngineConfig::try_from(config.clone())?;
    config.check()?;
    Ok(config)
}

impl Prepared {
    pub(crate) const fn stream_plan(&self) -> Option<StreamPlan> {
        self.plan
    }

    /// For a pipeline depth, whose presser always runs a speech detector.
    pub(crate) fn behind_speech_gate(self) -> Self {
        Self {
            config: aria_voice::stt::behind_speech_gate(self.config),
            ..self
        }
    }

    pub(crate) fn load(self) -> Result<Box<dyn Recognizer>, TranscriptionError> {
        self.config.load(&CancelToken::never())
    }
}

pub(crate) fn warm_up(
    recognizer: &dyn Recognizer,
    language: &Language,
) -> Result<(), TranscriptionError> {
    recognizer.recognize_with(&tone(), language, &CancelToken::never())?;
    Ok(())
}

/// A silent warm-up can leave the engine cold.
fn tone() -> Vec<f32> {
    let rate = CANONICAL_SAMPLE_RATE as f32;
    (0..CANONICAL_SAMPLE_RATE)
        .map(|sample| 0.1 * (std::f32::consts::TAU * 440.0 * sample as f32 / rate).sin())
        .collect()
}

#[cfg(test)]
mod tests {
    use aria_kit::transcription::SILENCE_FLOOR;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn mlx_requires_a_local_checkpoint_and_loads_it_through_the_interpreter() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let interpreter = root.join("python");
        fs::write(
            &interpreter,
            r#"#!/bin/sh
[ -f "$3/model.safetensors" ] || exit 1
echo '{"ok":true,"ready":true,"protocol":1}'
while read -r request; do echo '{"ok":true,"text":"hello"}'; done
"#,
        )
        .unwrap();
        fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o700)).unwrap();

        for model in [None, Some(root.join("checkpoint"))] {
            let path = model
                .clone()
                .unwrap_or_else(|| root.join(".aria/models/parakeet-mlx"));
            let engine = Engine {
                backend: PARAKEET_MLX.to_owned(),
                model,
                python: Some(interpreter.clone()),
                agreement: None,
                device: None,
                language: None,
            };
            let resolved = resolve(&engine, root).unwrap();
            assert_eq!(resolved.model, path);
            assert_eq!(resolved.device, Device::Gpu);
            assert!(prepare_job(&engine, root).is_err());

            fs::create_dir_all(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            crate::write_entry(&path.join("config.json"), "{}");
            crate::write_entry(&path.join("model.safetensors"), "weights");
            let (_, prepared) = prepare_job(&engine, root).unwrap();
            assert!(prepared.stream_plan().is_none());
            let recognizer = prepared.load().unwrap();
            warm_up(recognizer.as_ref(), &resolved.language).unwrap();
        }
    }

    #[test]
    fn the_warm_up_is_loud_enough_for_an_engine_that_skips_silence() {
        let samples = tone();
        let energy =
            samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32;

        assert!(energy >= SILENCE_FLOOR, "{energy}");
    }
}
