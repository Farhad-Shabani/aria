//! Runtime engine selection over the speech-to-text contract in `aria-kit`.

use std::path::{Path, PathBuf};

use crate::config::{SttBackend, SttConfig, SystemTranscriptionEngine};

use aria_settings::config::{model_folder, models_dir};
use aria_stt::EngineConfig;
use aria_stt::cohere::CohereConfig;
use aria_stt::moonshine::MoonshineConfig;
use aria_stt::nemotron::NemotronConfig;
use aria_stt::parakeet::ParakeetConfig;
// MLX runs hand-written Metal kernels, so this backend is wired up only on
// Apple hardware.
#[cfg(target_os = "macos")]
use aria_stt::parakeet_mlx::ParakeetMlxConfig;
use aria_stt::tinyasr::TinyAsrConfig;
use aria_stt::whisper::{SpeechCheck, WhisperConfig};
use aria_stt::whisper_candle::WhisperCandleConfig;

pub use aria_kit::backend::ModelError;
pub use aria_kit::transcription::{
    Cadence, ChunkStream, Emitted, Engine, Hypothesis, Incomplete, Language, LanguageCode,
    LanguageCodeError, Mode, Operation, Recognizer, Stream, Streaming, StreamingEngine, Transcript,
    TranscriptSegment, TranscriptUpdate, Transcription, TranscriptionError, Whole, WindowOpening,
};

impl TryFrom<SttConfig> for EngineConfig {
    type Error = TranscriptionError;

    fn try_from(config: SttConfig) -> Result<Self, TranscriptionError> {
        match config {
            SttConfig::Whisper { model } => Ok(Self::Whisper(WhisperConfig::new(model))),
            SttConfig::WhisperCandle { model_directory } => Ok(Self::WhisperCandle(
                WhisperCandleConfig::new(model_directory),
            )),
            SttConfig::Parakeet {
                model_directory,
                device,
            } => Ok(Self::Parakeet(ParakeetConfig::new(model_directory, device))),
            SttConfig::Moonshine { model_directory } => {
                Ok(Self::Moonshine(MoonshineConfig::new(model_directory)))
            }
            SttConfig::Nemotron { model_directory } => {
                Ok(Self::Nemotron(NemotronConfig::new(model_directory)))
            }
            SttConfig::Cohere { model_directory } => {
                Ok(Self::Cohere(CohereConfig::new(model_directory)))
            }
            SttConfig::TinyAsr { model_directory } => {
                Ok(Self::TinyAsr(TinyAsrConfig::new(model_directory)))
            }
            #[cfg(target_os = "macos")]
            SttConfig::ParakeetMlx { model, interpreter } => {
                Ok(Self::ParakeetMlx(ParakeetMlxConfig { interpreter, model }))
            }
            #[cfg(not(target_os = "macos"))]
            SttConfig::ParakeetMlx { .. } => Err(TranscriptionError::UnsupportedBackend {
                backend: aria_settings::config::backend::PARAKEET_MLX,
            }),
        }
    }
}

/// Use only when the pipeline checks for speech. Whisper skips its volume
/// check so it won't reject quiet speech the detector found.
pub fn behind_speech_gate(mut engine: EngineConfig) -> EngineConfig {
    if let EngineConfig::Whisper(config) = &mut engine {
        config.speech_check = SpeechCheck::Caller;
    }
    engine
}

/// Whether the engine decodes while audio arrives, as the engine declares.
pub(crate) fn streams(config: &SttConfig) -> bool {
    EngineConfig::try_from(config.clone()).is_ok_and(|engine| engine.stream().is_some())
}

/// Refuses a language the engine can't write, as far as its folder tells
/// without loading it.
pub fn check_language(config: &SttConfig, language: &Language) -> Result<(), TranscriptionError> {
    EngineConfig::try_from(config.clone())?.check_language(language)
}

fn parakeet_default_files_present(primary: &Path) -> bool {
    aria_stt::parakeet::MODEL
        .files
        .iter()
        .all(|file| primary.join(file.file_name).is_file())
}

pub fn parakeet_fallback(home: &Path, configured: Option<&Path>) -> Option<PathBuf> {
    let models = models_dir(home);
    let primary = models.join(model_folder::PARAKEET);
    if configured.is_some_and(|path| path != primary) || parakeet_default_files_present(&primary) {
        return None;
    }
    model_folder::PARAKEET_LEGACY
        .iter()
        .find_map(|&(folder, files)| {
            let legacy = models.join(folder);
            aria_kit::backend::validate_model_directory(legacy.clone(), files)
                .ok()
                .map(|_| legacy)
        })
}

pub fn resolve_parakeet_fallback(mut config: SttConfig, home: &Path) -> SttConfig {
    if let SttConfig::Parakeet {
        model_directory, ..
    } = &mut config
        && let Some(legacy) = parakeet_fallback(home, Some(model_directory))
    {
        *model_directory = legacy;
    }
    config
}

pub fn resolve_backend_fallback(backend: SttBackend, home: &Path) -> SttBackend {
    match backend {
        SttBackend::Local(config) => SttBackend::Local(resolve_parakeet_fallback(config, home)),
        server @ SttBackend::Server(_) => server,
    }
}

pub fn resolve_system_transcription_fallback(
    engine: SystemTranscriptionEngine,
    home: &Path,
) -> SystemTranscriptionEngine {
    engine.map_config(|config| resolve_parakeet_fallback(config, home))
}

pub fn parakeet_upgrade_ready(running: &SttBackend, configured: &SttBackend, home: &Path) -> bool {
    let (
        SttBackend::Local(SttConfig::Parakeet {
            model_directory: running_dir,
            ..
        }),
        SttBackend::Local(SttConfig::Parakeet {
            model_directory: configured_dir,
            ..
        }),
    ) = (running, configured)
    else {
        return false;
    };
    let models = models_dir(home);
    let primary = models.join(model_folder::PARAKEET);
    model_folder::PARAKEET_LEGACY
        .iter()
        .any(|(folder, _)| *running_dir == models.join(folder))
        && *configured_dir == primary
        && parakeet_default_files_present(&primary)
}

/// Resolves the model a backend would load, without reading it or starting a
/// child.
pub fn check_model(config: &SttConfig) -> Result<String, TranscriptionError> {
    let checked = EngineConfig::try_from(config.clone())?.check()?;
    let checked = checked.display();
    Ok(match config {
        SttConfig::ParakeetMlx { model, .. } => {
            format!("{checked}, model {model} from its own cache")
        }
        SttConfig::Whisper { .. }
        | SttConfig::WhisperCandle { .. }
        | SttConfig::Parakeet { .. }
        | SttConfig::Moonshine { .. }
        | SttConfig::Nemotron { .. }
        | SttConfig::Cohere { .. }
        | SttConfig::TinyAsr { .. } => checked.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use tempfile::TempDir;

    use crate::config::SttDevice;
    use aria_primitives::file_inspection::InspectionError;

    use super::*;

    #[test]
    fn the_settings_streaming_list_is_the_engines_that_declare_a_stream() {
        use aria_settings::config::backend;
        let models = Path::new("/models");
        let configs = [
            SttConfig::Whisper {
                model: models.join("whisper.bin"),
            },
            SttConfig::WhisperCandle {
                model_directory: models.to_path_buf(),
            },
            SttConfig::Parakeet {
                model_directory: models.to_path_buf(),
                device: SttDevice::Cpu,
            },
            SttConfig::Moonshine {
                model_directory: models.to_path_buf(),
            },
            SttConfig::Nemotron {
                model_directory: models.to_path_buf(),
            },
            SttConfig::Cohere {
                model_directory: models.to_path_buf(),
            },
            SttConfig::TinyAsr {
                model_directory: models.to_path_buf(),
            },
            #[cfg(target_os = "macos")]
            SttConfig::ParakeetMlx {
                model: "mlx-community/parakeet-tdt-0.6b-v3".to_owned(),
                interpreter: models.join("python3"),
            },
        ];
        let mut named = Vec::new();
        for config in configs {
            let engine = config.backend_name();
            assert_eq!(
                streams(&config),
                backend::STREAMING.contains(&engine),
                "{engine}"
            );
            named.push(engine);
        }
        #[cfg(target_os = "macos")]
        assert_eq!(named, backend::LOCAL, "every local engine is checked");
    }

    const SECURE_MODE: u32 = 0o644;

    fn model_directory() -> TempDir {
        let directory = TempDir::new().expect("test directory should be created");
        write_model_file(directory.path(), "vocab.txt", SECURE_MODE);
        directory
    }

    fn write_model_file(directory: &Path, name: &str, mode: u32) {
        let path = directory.join(name);
        fs::write(&path, []).expect("test model file should be written");
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .expect("test model file permissions should be set");
    }

    #[test]
    fn each_backend_is_checked_against_its_own_layout() {
        let directory = model_directory();
        let models = directory.path().to_path_buf();

        let whisper = check_model(&SttConfig::Whisper {
            model: models.join("vocab.txt"),
        })
        .expect("a whisper model is one file");
        let parakeet = check_model(&SttConfig::Parakeet {
            model_directory: models.clone(),
            device: SttDevice::Cpu,
        })
        .expect("a parakeet model is a directory holding vocab.txt");
        for name in [
            "tokenizer.json",
            "encoder_model.onnx",
            "decoder_model_merged.onnx",
        ] {
            write_model_file(&models, name, SECURE_MODE);
        }
        let moonshine = check_model(&SttConfig::Moonshine {
            model_directory: models,
        })
        .expect("a moonshine model is a directory holding its graphs and tokenizer");

        assert!(whisper.ends_with("vocab.txt"));
        assert!(!parakeet.ends_with("vocab.txt"));
        assert_eq!(parakeet, moonshine);
    }

    /// parakeet-mlx names two things: an interpreter that must run, and a
    /// repository the child fetches for itself.
    #[cfg(target_os = "macos")]
    #[test]
    fn parakeet_mlx_checks_the_interpreter_and_leaves_the_repository_alone() {
        const EXECUTABLE_MODE: u32 = 0o755;
        const MODEL: &str = "mlx-community/parakeet-tdt-0.6b-v3";
        let directory = model_directory();
        write_model_file(directory.path(), "python3", EXECUTABLE_MODE);
        let mlx = |interpreter: &str| SttConfig::ParakeetMlx {
            model: MODEL.to_owned(),
            interpreter: directory.path().join(interpreter),
        };

        let checked = check_model(&mlx("python3")).expect("an executable interpreter is usable");
        let unusable = check_model(&mlx("vocab.txt")).expect_err("a file that cannot run is not");

        assert!(checked.contains("python3"));
        assert!(checked.contains(MODEL));
        assert!(matches!(unusable, TranscriptionError::Load { .. }));
    }

    #[test]
    fn a_whisper_model_that_is_a_directory_is_refused() {
        let directory = model_directory();

        let error = check_model(&SttConfig::Whisper {
            model: directory.path().to_path_buf(),
        })
        .expect_err("whisper needs a file, not a directory");

        assert!(matches!(
            error,
            TranscriptionError::Model {
                backend: aria_settings::config::backend::WHISPER,
                source: ModelError::Path(InspectionError::NotRegularFile { .. }),
            }
        ));
    }

    #[test]
    fn parakeet_falls_back_to_usable_legacy_folder_until_default_is_complete() {
        let home = TempDir::new().expect("test home should be created");
        let models = models_dir(home.path());
        let primary = models.join(model_folder::PARAKEET);
        let legacy_w8 = models.join(model_folder::PARAKEET_W8);
        let legacy = models.join(model_folder::PARAKEET_FP32);
        let resolve = |dir: std::path::PathBuf| match resolve_parakeet_fallback(
            SttConfig::Parakeet {
                model_directory: dir,
                device: SttDevice::Cpu,
            },
            home.path(),
        ) {
            SttConfig::Parakeet {
                model_directory, ..
            } => model_directory,
            other => panic!("expected parakeet config, got {other:?}"),
        };

        assert_eq!(resolve(primary.clone()), primary);
        assert_eq!(parakeet_fallback(home.path(), None), None);

        fs::create_dir_all(&legacy).unwrap();
        fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755)).unwrap();
        write_model_file(&legacy, "vocab.txt", SECURE_MODE);
        assert_eq!(parakeet_fallback(home.path(), None), None);
        assert_eq!(resolve(primary.clone()), primary);

        for name in model_folder::PARAKEET_FP32_FILES {
            write_model_file(&legacy, name, SECURE_MODE);
        }
        for name in model_folder::PARAKEET_FP32_FILES {
            fs::remove_file(legacy.join(name)).unwrap();
            assert_eq!(parakeet_fallback(home.path(), None), None, "missing {name}");
            write_model_file(&legacy, name, 0o666);
            assert_eq!(
                parakeet_fallback(home.path(), None),
                None,
                "untrusted {name}"
            );
            write_model_file(&legacy, name, SECURE_MODE);
        }
        assert_eq!(parakeet_fallback(home.path(), None).as_ref(), Some(&legacy));
        assert_eq!(resolve(primary.clone()), legacy);

        fs::create_dir_all(&legacy_w8).unwrap();
        fs::set_permissions(&legacy_w8, fs::Permissions::from_mode(0o755)).unwrap();
        write_model_file(&legacy_w8, "vocab.txt", SECURE_MODE);
        assert_eq!(parakeet_fallback(home.path(), None).as_ref(), Some(&legacy));
        for name in model_folder::PARAKEET_W8_FILES {
            write_model_file(&legacy_w8, name, SECURE_MODE);
        }
        assert_eq!(
            parakeet_fallback(home.path(), None).as_ref(),
            Some(&legacy_w8)
        );
        assert_eq!(resolve(primary.clone()), legacy_w8);

        fs::create_dir_all(&primary).unwrap();
        write_model_file(&primary, "vocab.txt", SECURE_MODE);
        assert_eq!(resolve(primary.clone()), legacy_w8);
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(&primary, &alias).unwrap();
        assert_eq!(resolve(alias.clone()), alias);

        let backend_for = |dir: &std::path::Path| {
            SttBackend::Local(SttConfig::Parakeet {
                model_directory: dir.to_path_buf(),
                device: SttDevice::Cpu,
            })
        };
        assert!(!parakeet_upgrade_ready(
            &backend_for(&legacy_w8),
            &backend_for(&primary),
            home.path(),
        ));

        for file in aria_stt::parakeet::MODEL.files {
            write_model_file(&primary, file.file_name, SECURE_MODE);
        }
        assert_eq!(resolve(primary.clone()), primary);
        assert!(parakeet_upgrade_ready(
            &backend_for(&legacy_w8),
            &backend_for(&primary),
            home.path(),
        ));
        assert!(parakeet_upgrade_ready(
            &backend_for(&legacy),
            &backend_for(&primary),
            home.path(),
        ));

        let custom = home.path().join("custom-tdt");
        assert_eq!(resolve(custom.clone()), custom);
        assert_eq!(resolve(legacy_w8.clone()), legacy_w8);
        assert_eq!(resolve(legacy.clone()), legacy);
    }
}
