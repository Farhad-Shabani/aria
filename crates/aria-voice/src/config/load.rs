//! Resolution of checked settings and defaults.

use std::path::{Path, PathBuf};

use aria_kit::audio::ReplayPace;
use aria_kit::transcription::{Language, TranscriptionError};

use super::{
    CaptureConfig, DictationConfig, PairingId, SpeakerConfig, SpeechDefaults, SttBackend,
    SttConfig, SttDevice, SystemTranscriptionConfig, SystemTranscriptionEngine, TtsBackend,
    TtsConfig, TtsFallback, TtsModel,
};
use aria_settings::config::{ConfigError, backend, model_file, model_folder, model_location};
use aria_settings::{
    CaptureChoice, CheckedSettings, DeviceName, InvalidValue, Key, LocalStt, PaceName, RunsOn,
    Speaker, SttChoice, SttDeviceName, TtsEngine, TtsFallbackName,
};

/// A HuggingFace repo id, resolved by the sidecar against its own cache.
pub const DEFAULT_PARAKEET_MLX_MODEL: &str = "mlx-community/parakeet-tdt-0.6b-v3";

const DEFAULT_SPEAKERS_DIR: &str = ".aria/speakers";
/// The engine that a setting makes system transcription run on a call in `language`: its own
/// backend, or the stt engine when that one streams. `None` when no setting chooses one that can
/// write the call.
fn chosen_system_transcription_engine(
    settings: &CheckedSettings,
    language: &Language,
    home: &Path,
) -> Option<SttConfig> {
    match settings.choices().system_transcription {
        Some(engine) => Some(SttConfig::local(
            engine,
            settings.system_transcription.model.as_deref(),
            system_transcription_device(settings.system_transcription.device),
            home,
        ))
        .filter(|engine| writes(engine, language)),
        // Auto stays on the CPU here: it picks the GPU for dictation alone.
        None => match settings.choices().stt_runs_on {
            RunsOn::Local => Some(SttConfig::load(settings, home, SttDevice::Cpu))
                .filter(crate::stt::streams)
                .filter(|engine| writes(engine, language)),
            RunsOn::Server => None,
        },
    }
}

/// A model that can't be read passes, so that loading it says what is wrong.
fn writes(engine: &SttConfig, language: &Language) -> bool {
    // Nobody named the call's language, so it can be English. An engine that can't write English
    // would write it in the one language it has.
    if *language == Language::Automatic {
        return crate::stt::check_language(engine, &Language::ENGLISH).is_ok();
    }
    !matches!(
        crate::stt::check_language(engine, language),
        Err(TranscriptionError::UnsupportedLanguage { .. })
    )
}

impl SystemTranscriptionConfig {
    /// The engine for a call in `language`, which a saved call keeps after the setting changes.
    ///
    /// Parakeet stands in when no setting chooses an engine system transcription can run, so
    /// changing dictation's model never turns system transcription off.
    pub fn load(
        settings: &CheckedSettings,
        language: &Language,
        home: &Path,
    ) -> Result<Self, ConfigError> {
        let transcription = chosen_system_transcription_engine(settings, language, home)
            .unwrap_or_else(|| SttConfig::local(LocalStt::Parakeet, None, SttDevice::Cpu, home));
        Ok(Self {
            engine: SystemTranscriptionEngine::new(transcription)?,
        })
    }
}

impl SpeakerConfig {
    pub fn load(speaker: &Speaker, home: &Path) -> Self {
        Self {
            model: model_location(
                speaker.model.as_deref(),
                model_file(model_folder::SPEAKER, &aria_speaker::wespeaker::MODEL[0]),
                home,
            ),
            segmentation_model: model_location(
                speaker.segmentation_model.as_deref(),
                model_file(
                    model_folder::SEGMENTATION,
                    &aria_segmentation::pyannote::MODEL[0],
                ),
                home,
            ),
            profiles_dir: speaker
                .profiles_dir
                .clone()
                .unwrap_or_else(|| home.join(DEFAULT_SPEAKERS_DIR)),
        }
    }
}

impl TtsConfig {
    pub fn load(settings: &CheckedSettings, home: &Path) -> Self {
        let tts = &settings.tts;
        let backend = match settings.choices().tts {
            TtsEngine::Kokoro => TtsBackend::Model(TtsModel::Kokoro {
                model: model_location(
                    tts.kokoro.model.as_deref(),
                    model_file(model_folder::KOKORO, &aria_tts::kokoro::MODEL[0]),
                    home,
                ),
                voices: model_location(
                    tts.kokoro.voices.as_deref(),
                    model_file(model_folder::KOKORO, &aria_tts::kokoro::MODEL[1]),
                    home,
                ),
            }),
            TtsEngine::Qwen => TtsBackend::Model(TtsModel::Qwen {
                model_dir: model_location(tts.qwen.model.as_deref(), model_folder::QWEN, home),
                tokenizer_dir: model_location(
                    tts.qwen.tokenizer.as_deref(),
                    model_folder::QWEN_TOKENIZER,
                    home,
                ),
            }),
            TtsEngine::System => TtsBackend::System,
        };
        let fallback = tts_fallback(tts.fallback);
        Self { backend, fallback }
    }
}

impl SpeechDefaults {
    pub fn load(settings: &CheckedSettings, engine: TtsEngine) -> Self {
        let choices = settings.choices();
        let voice = match engine {
            TtsEngine::Kokoro => &choices.voices.kokoro,
            TtsEngine::Qwen => &choices.voices.qwen,
            TtsEngine::System => &choices.voices.system,
        };
        Self {
            voice: voice.clone(),
            rate: choices.rate,
        }
    }
}

/// The settings table that makes Aria load a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Stt,
    SystemTranscription,
    Tts,
    Speaker,
}

impl std::fmt::Display for Section {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Stt => "stt",
            Self::SystemTranscription => "transcription",
            Self::Tts => "tts",
            Self::Speaker => "speaker",
        })
    }
}

/// A model file or folder Aria loads. `engine` is `None` for the speaker
/// models, which have no engine choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModel {
    pub section: Section,
    pub engine: Option<&'static str>,
    pub path: PathBuf,
}

/// The models `settings` make Aria load. The local engine counts while the
/// server recognizes, since going back loads it.
pub fn loaded_models(settings: &CheckedSettings, home: &Path) -> Vec<LoadedModel> {
    let mut models = Vec::new();
    let mut add = |section, engine, path| {
        models.push(LoadedModel {
            section,
            engine,
            path,
        });
    };
    // Only the model path is read, which no device changes.
    let engine = SttConfig::load(settings, home, SttDevice::Cpu);
    let name = engine.backend_name();
    if let Some(path) = engine.model_path() {
        add(Section::Stt, Some(name), path);
    }
    // Fallback Parakeet isn't any setting's choice, so it stays deletable.
    // System transcription then reports it missing when a session starts.
    if let Some(engine) = chosen_system_transcription_engine(
        settings,
        &settings.choices().transcription_language,
        home,
    ) && let Ok(system_transcription) = SystemTranscriptionEngine::new(engine)
        && let Some(path) = system_transcription.config().clone().model_path()
    {
        add(
            Section::SystemTranscription,
            Some(system_transcription.backend_name()),
            path,
        );
    }
    let tts = TtsConfig::load(settings, home);
    let engine = Some(tts.backend.name());
    match tts.backend {
        TtsBackend::Model(TtsModel::Kokoro { model, voices }) => {
            add(Section::Tts, engine, model);
            add(Section::Tts, engine, voices);
        }
        TtsBackend::Model(TtsModel::Qwen {
            model_dir,
            tokenizer_dir,
        }) => {
            add(Section::Tts, engine, model_dir);
            add(Section::Tts, engine, tokenizer_dir);
        }
        TtsBackend::System => {}
    }
    let speaker = SpeakerConfig::load(&settings.speaker, home);
    add(Section::Speaker, None, speaker.model);
    add(Section::Speaker, None, speaker.segmentation_model);
    models
}

fn tts_fallback(file_value: Option<TtsFallbackName>) -> TtsFallback {
    match file_value {
        None | Some(TtsFallbackName::None) => TtsFallback::None,
        Some(TtsFallbackName::System) => TtsFallback::System,
    }
}

impl DictationConfig {
    /// `auto` is the device `stt.device = "auto"` stands for, which depends on
    /// how the caller runs the model.
    pub fn load(
        settings: &CheckedSettings,
        home: &Path,
        pairing: Option<PairingId>,
        auto: SttDevice,
    ) -> Self {
        let choices = settings.choices();
        Self {
            capture: match &choices.capture {
                CaptureChoice::Microphone => CaptureConfig::Microphone,
                CaptureChoice::WavFile { path } => CaptureConfig::WavFile {
                    path: path.clone(),
                    pace: replay_pace(settings.capture.pace),
                },
            },
            stt: SttBackend::load(settings, home, pairing, auto),
            stt_language: choices.stt_language.clone(),
            dictation_timeouts: choices.timeouts,
        }
    }
}

fn replay_pace(pace: Option<PaceName>) -> ReplayPace {
    match pace {
        None | Some(PaceName::Immediate) => ReplayPace::Immediate,
        Some(PaceName::Realtime) => ReplayPace::Realtime,
    }
}

impl SttBackend {
    pub fn load(
        settings: &CheckedSettings,
        home: &Path,
        pairing: Option<PairingId>,
        auto: SttDevice,
    ) -> Self {
        match settings.choices().stt_runs_on {
            RunsOn::Server => Self::Server(pairing),
            RunsOn::Local => Self::Local(SttConfig::load(settings, home, auto)),
        }
    }
}

impl SttConfig {
    /// The local engine, which the settings keep while the server recognizes.
    pub fn load(settings: &CheckedSettings, home: &Path, auto: SttDevice) -> Self {
        let stt = &settings.stt;
        match &settings.choices().stt {
            SttChoice::ParakeetMlx { interpreter } => Self::ParakeetMlx {
                model: stt
                    .model
                    .clone()
                    .unwrap_or_else(|| DEFAULT_PARAKEET_MLX_MODEL.to_owned()),
                interpreter: interpreter.clone(),
            },
            SttChoice::Local(engine) => Self::local(
                *engine,
                stt.model.as_deref().map(Path::new),
                stt_device(stt.device, auto),
                home,
            ),
        }
    }

    pub fn local(engine: LocalStt, model: Option<&Path>, device: SttDevice, home: &Path) -> Self {
        match engine {
            LocalStt::Whisper => Self::Whisper {
                model: model_location(
                    model,
                    model_file(model_folder::WHISPER, &aria_stt::whisper::MODEL.files[0]),
                    home,
                ),
            },
            LocalStt::WhisperCandle => Self::WhisperCandle {
                model_directory: model_location(model, model_folder::WHISPER_CANDLE, home),
            },
            LocalStt::Parakeet => Self::Parakeet {
                model_directory: model_location(model, model_folder::PARAKEET, home),
                device,
            },
            LocalStt::Moonshine => Self::Moonshine {
                model_directory: model_location(model, model_folder::MOONSHINE, home),
            },
            LocalStt::Nemotron => Self::Nemotron {
                model_directory: model_location(model, model_folder::NEMOTRON, home),
            },
            LocalStt::Cohere => Self::Cohere {
                model_directory: model_location(model, model_folder::COHERE, home),
            },
            LocalStt::TinyAsr => Self::TinyAsr {
                model_directory: model_location(model, model_folder::TINYASR, home),
            },
        }
    }
}

/// The defaults of an engine a caller names, not the file.
pub(super) fn stt_defaults(backend: &str, home: &Path) -> Result<SttConfig, ConfigError> {
    match LocalStt::named(backend) {
        // A retry loads the engine for one use, which the CPU loads fastest.
        Some(engine) => Ok(SttConfig::local(engine, None, SttDevice::Cpu, home)),
        None if backend == backend::PARAKEET_MLX => Err(ConfigError::Invalid {
            key: Key::SttInterpreter,
            source: InvalidValue::Required {
                backend: backend::PARAKEET_MLX.to_owned(),
            },
        }),
        None => Err(ConfigError::Invalid {
            key: Key::SttBackend,
            source: InvalidValue::Unsupported {
                value: backend.to_owned(),
                supported: backend::LOCAL.join(", "),
            },
        }),
    }
}

fn stt_device(device: Option<SttDeviceName>, auto: SttDevice) -> SttDevice {
    match device.unwrap_or_default() {
        SttDeviceName::Auto => auto,
        SttDeviceName::Cpu => SttDevice::Cpu,
        SttDeviceName::Gpu => SttDevice::Gpu,
    }
}

fn system_transcription_device(device: Option<DeviceName>) -> SttDevice {
    match device {
        None | Some(DeviceName::Cpu) => SttDevice::Cpu,
        Some(DeviceName::Gpu) => SttDevice::Gpu,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_kit::synthesis::{SpeakingRate, Voice};
    use aria_settings::Loaded;
    use aria_settings::config::tts_backend;
    use aria_settings::testing::{file, test_home};

    fn for_calls(
        file: &CheckedSettings,
        home: &Path,
    ) -> Result<SystemTranscriptionConfig, ConfigError> {
        SystemTranscriptionConfig::load(file, &file.choices().transcription_language, home)
    }

    #[test]
    fn the_server_recognizes_and_the_local_model_stays_in_use() {
        let file = file(
            "[stt]\nbackend = \"whisper\"\nmodel = \"/models/whisper\"\nruns_on = \"server\"\n",
        );

        let pairing = PairingId::new([7; 32]);
        assert_eq!(
            SttBackend::load(&file, &test_home(), Some(pairing.clone()), SttDevice::Cpu),
            SttBackend::Server(Some(pairing))
        );
        let models = loaded_models(&file, Path::new("/missing-home"));
        assert!(models.iter().any(|model| model.section == Section::Stt
            && model.engine == Some(backend::WHISPER)
            && model.path == Path::new("/models/whisper")));
    }

    #[test]
    fn system_transcription_runs_locally_while_dictation_uses_a_server() {
        let server = "[stt]\nbackend = \"moonshine\"\nruns_on = \"server\"\n";
        let engine = |text: &str| {
            for_calls(&file(text), &test_home())
                .unwrap()
                .engine
                .backend_name()
        };
        assert_eq!(engine(server), backend::PARAKEET);
        let moonshine = format!("{server}[transcription]\nbackend = \"moonshine\"\n");
        assert_eq!(engine(&moonshine), backend::MOONSHINE);
    }

    #[test]
    fn capture_defaults_to_the_microphone() {
        let capture = DictationConfig::load(&file(""), &test_home(), None, SttDevice::Cpu).capture;
        assert_eq!(capture, CaptureConfig::Microphone);
    }

    #[test]
    fn capture_resolves_a_wav_file_backend() {
        let file = file("[capture]\nbackend = \"wav_file\"\npath = \"~/fixture.wav\"\n");
        assert_eq!(
            DictationConfig::load(&file, &test_home(), None, SttDevice::Cpu).capture,
            CaptureConfig::WavFile {
                path: PathBuf::from("/home/user/fixture.wav"),
                pace: ReplayPace::Immediate,
            }
        );
    }

    #[test]
    fn capture_resolves_a_paced_replay() {
        let file = file(
            "[capture]\nbackend = \"wav_file\"\npath = \"/fixture.wav\"\npace = \"realtime\"\n",
        );
        assert!(matches!(
            DictationConfig::load(&file, &test_home(), None, SttDevice::Cpu).capture,
            CaptureConfig::WavFile {
                pace: ReplayPace::Realtime,
                ..
            }
        ));
    }

    #[test]
    fn each_backend_falls_back_to_its_own_model() {
        let defaults = [
            (
                "whisper",
                SttConfig::Whisper {
                    model: PathBuf::from(
                        "/home/user/.aria/models/whisper/ggml-large-v3-turbo-q8_0.bin",
                    ),
                },
            ),
            (
                "parakeet",
                SttConfig::Parakeet {
                    model_directory: PathBuf::from(
                        "/home/user/.aria/models/parakeet/parakeet-ultra-w8",
                    ),
                    device: SttDevice::Cpu,
                },
            ),
            (
                "moonshine",
                SttConfig::Moonshine {
                    model_directory: PathBuf::from("/home/user/.aria/models/moonshine/base"),
                },
            ),
            (
                "nemotron",
                SttConfig::Nemotron {
                    model_directory: PathBuf::from(
                        "/home/user/.aria/models/nemotron/nemotron-speech-streaming-en-0.6b",
                    ),
                },
            ),
            (
                "cohere",
                SttConfig::Cohere {
                    model_directory: PathBuf::from(
                        "/home/user/.aria/models/cohere/cohere-transcribe-2.0",
                    ),
                },
            ),
        ];

        for (backend, expected) in defaults {
            let stt =
                stt_defaults(backend, Path::new("/home/user")).expect("a default must resolve");
            assert_eq!(stt, expected, "{backend}");
        }
    }

    #[test]
    fn stt_resolves_a_parakeet_model_directory() {
        let file = file("[stt]\nbackend = \"parakeet\"\nmodel = \"~/models/tdt\"\n");
        assert_eq!(
            SttBackend::load(&file, &test_home(), None, SttDevice::Cpu),
            SttBackend::Local(SttConfig::Parakeet {
                model_directory: PathBuf::from("/home/user/models/tdt"),
                device: SttDevice::Cpu,
            })
        );
    }

    #[test]
    fn an_auto_device_is_the_one_the_caller_names_and_an_explicit_one_wins() {
        let device = |line: &str, auto| {
            let file = file(&format!("[stt]\nbackend = \"parakeet\"\n{line}"));
            match SttConfig::load(&file, &test_home(), auto) {
                SttConfig::Parakeet { device, .. } => device,
                other => panic!("parakeet stays the engine, got {other:?}"),
            }
        };

        assert_eq!(device("", SttDevice::Gpu), SttDevice::Gpu);
        assert_eq!(
            device("device = \"auto\"\n", SttDevice::Gpu),
            SttDevice::Gpu
        );
        assert_eq!(
            device("device = \"auto\"\n", SttDevice::Cpu),
            SttDevice::Cpu
        );
        assert_eq!(device("device = \"cpu\"\n", SttDevice::Gpu), SttDevice::Cpu);
        assert_eq!(device("device = \"gpu\"\n", SttDevice::Cpu), SttDevice::Gpu);
    }

    #[test]
    fn mac_audio_runs_an_auto_stt_table_on_the_cpu() {
        let file = file("[stt]\nbackend = \"parakeet\"\ndevice = \"auto\"\n");

        let system_transcription = for_calls(&file, &test_home())
            .expect("parakeet streams, so system transcription reuses it");

        assert_eq!(
            system_transcription.engine,
            SystemTranscriptionEngine::new(SttConfig::Parakeet {
                model_directory: PathBuf::from(
                    "/home/user/.aria/models/parakeet/parakeet-ultra-w8"
                ),
                device: SttDevice::Cpu,
            })
            .unwrap()
        );
    }

    #[test]
    fn parakeet_mlx_keeps_its_model_as_a_repo_id() {
        let file = file(
            "[stt]\nbackend = \"parakeet-mlx\"\ninterpreter = \"~/py\"\n\
             model = \"mlx-community/whisper\"\n",
        );
        assert_eq!(
            SttBackend::load(&file, &test_home(), None, SttDevice::Cpu),
            SttBackend::Local(SttConfig::ParakeetMlx {
                model: "mlx-community/whisper".to_owned(),
                interpreter: PathBuf::from("/home/user/py"),
            })
        );
    }

    #[test]
    fn defaults_for_an_unknown_engine_are_refused() {
        let error = stt_defaults("vosk", Path::new("/home/user"))
            .expect_err("an unknown backend must be rejected");
        // A retry never names the server, so the list offers only local engines.
        assert!(matches!(
            error,
            ConfigError::Invalid {
                key: Key::SttBackend,
                source: InvalidValue::Unsupported { ref supported, .. },
            } if !supported.contains(backend::SERVER) && supported.contains(backend::PARAKEET_MLX)
        ));
    }

    #[test]
    fn tts_defaults_to_the_system_backend_without_a_fallback() {
        let defaults = file("");
        let tts = TtsConfig::load(&defaults, &test_home());

        assert_eq!(
            tts,
            TtsConfig {
                backend: TtsBackend::System,
                fallback: TtsFallback::None,
            }
        );
    }

    #[test]
    fn tts_resolves_a_voice_and_rate() {
        let file = file("[tts]\nrate = 1.5\n[tts.system]\nvoice = \"Samantha\"\n");

        let saved = SpeechDefaults::load(&file, TtsEngine::System);

        assert_eq!(saved.voice, Some(Voice::new("Samantha").expect("valid")));
        assert_eq!(saved.rate, SpeakingRate::new(1.5).expect("valid"));
    }

    #[test]
    fn each_engine_keeps_its_own_voice() {
        let voices = "[tts.system]\nvoice = \"Samantha\"\n[tts.kokoro]\nvoice = \"af_heart\"\n";
        let voice = |engine| SpeechDefaults::load(&file(voices), engine).voice;

        assert_eq!(
            voice(TtsEngine::System),
            Some(Voice::new("Samantha").expect("valid"))
        );
        assert_eq!(
            voice(TtsEngine::Kokoro),
            Some(Voice::new("af_heart").expect("valid"))
        );
        assert_eq!(voice(TtsEngine::Qwen), None);
    }

    #[test]
    fn tts_resolves_kokoro_with_its_own_model_defaults() {
        let file = file("[tts]\nbackend = \"kokoro\"\nfallback = \"system\"\n");

        let tts = TtsConfig::load(&file, &test_home());

        assert_eq!(
            tts.backend,
            TtsBackend::Model(TtsModel::Kokoro {
                model: PathBuf::from("/home/user/.aria/models/kokoro/kokoro.onnx"),
                voices: PathBuf::from("/home/user/.aria/models/kokoro/voices.bin"),
            })
        );
        assert_eq!(tts.fallback, TtsFallback::System);
    }

    #[test]
    fn tts_resolves_qwen_with_its_own_directory_defaults() {
        let qwen = file("[tts]\nbackend = \"qwen\"\n");
        let tts = TtsConfig::load(&qwen, &test_home());

        assert_eq!(
            tts.backend,
            TtsBackend::Model(TtsModel::Qwen {
                model_dir: PathBuf::from("/home/user/.aria/models/qwen/qwen3-tts-0.6b-customvoice"),
                tokenizer_dir: PathBuf::from("/home/user/.aria/models/qwen/qwen3-tts-tokenizer"),
            })
        );
    }

    #[test]
    fn system_transcription_inherits_the_transcription_model() {
        let home = Path::new("/home/user");
        let loaded = loaded_models(&file("[stt]\nbackend = \"parakeet\"\n"), home);
        let models = home.join(".aria/models");

        assert_eq!(
            loaded,
            [
                LoadedModel {
                    section: Section::Stt,
                    engine: Some(backend::PARAKEET),
                    path: models.join("parakeet/parakeet-ultra-w8"),
                },
                LoadedModel {
                    section: Section::SystemTranscription,
                    engine: Some(backend::PARAKEET),
                    path: models.join("parakeet/parakeet-ultra-w8"),
                },
                LoadedModel {
                    section: Section::Speaker,
                    engine: None,
                    path: models.join("wespeaker/en/model.onnx"),
                },
                LoadedModel {
                    section: Section::Speaker,
                    engine: None,
                    path: models.join("pyannote/segmentation-3.0.onnx"),
                },
            ],
            "System transcription inherits the speech model"
        );
    }

    #[test]
    fn a_configured_model_path_is_the_one_loaded() {
        let file = file("[stt]\nbackend = \"parakeet\"\nmodel = \"~/tdt\"\n");

        let loaded = loaded_models(&file, Path::new("/home/user"));

        assert!(loaded.iter().any(
            |model| model.section == Section::Stt && model.path == Path::new("/home/user/tdt")
        ));
        assert!(
            loaded
                .iter()
                .any(|model| model.section == Section::SystemTranscription
                    && model.path == Path::new("/home/user/tdt"))
        );
    }

    #[test]
    fn system_transcription_inherits_a_streaming_transcription_backend() {
        let system_transcription =
            for_calls(&file("[stt]\nbackend = \"moonshine\"\n"), &test_home())
                .expect("moonshine must be inherited");

        assert_eq!(
            system_transcription,
            SystemTranscriptionConfig {
                engine: SystemTranscriptionEngine::new(SttConfig::Moonshine {
                    model_directory: PathBuf::from("/home/user/.aria/models/moonshine/base"),
                })
                .unwrap(),
            }
        );
    }

    #[test]
    fn mac_audio_runs_the_dictation_model_it_can_and_parakeet_otherwise() {
        for &engine in backend::LOCAL {
            let interpreter = if engine == backend::PARAKEET_MLX {
                "interpreter = \"/usr/bin/python3\"\n"
            } else {
                ""
            };
            let file = file(&format!("[stt]\nbackend = \"{engine}\"\n{interpreter}"));
            let system_transcription =
                for_calls(&file, &test_home()).expect("System transcription always loads");
            let ran = system_transcription.engine.backend_name();
            let expected = if backend::STREAMING.contains(&engine) && engine != backend::TINYASR {
                engine
            } else {
                backend::PARAKEET
            };
            assert_eq!(ran, expected, "{engine}");
        }
    }

    fn home_with_a_persian_model() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let folder = aria_settings::config::models_dir(home.path()).join(model_folder::TINYASR);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("language.txt"), "fa\n").unwrap();
        home
    }

    #[test]
    fn a_one_language_model_takes_only_calls_in_the_language_it_writes() {
        let home = home_with_a_persian_model();
        let dictation = "[stt]\nbackend = \"tinyasr\"\n";
        let own = "[transcription]\nbackend = \"tinyasr\"\n";
        // What dictation is set to says nothing about the model.
        let dictated_in = |language| format!("{dictation}language = \"{language}\"\n");
        for settings in [
            dictation.to_owned(),
            dictated_in("fa"),
            dictated_in("en"),
            dictated_in("auto"),
            own.to_owned(),
        ] {
            let file = file(&settings);
            for (call, expected) in [
                ("fa", backend::TINYASR),
                ("fa-IR", backend::TINYASR),
                ("en", backend::PARAKEET),
                ("auto", backend::PARAKEET),
            ] {
                let loaded =
                    SystemTranscriptionConfig::load(&file, &call.parse().unwrap(), home.path())
                        .unwrap();

                assert_eq!(
                    loaded.engine.backend_name(),
                    expected,
                    "{call} call with {settings}"
                );
            }
        }
    }

    #[test]
    fn a_call_in_a_language_an_english_model_lacks_runs_on_parakeet() {
        for english in [backend::MOONSHINE, backend::NEMOTRON] {
            let file = file(&format!("[transcription]\nbackend = \"{english}\"\n"));
            for (call, expected) in [
                ("fr", backend::PARAKEET),
                ("en-GB", english),
                ("auto", english),
            ] {
                let loaded =
                    SystemTranscriptionConfig::load(&file, &call.parse().unwrap(), &test_home())
                        .unwrap();

                assert_eq!(
                    loaded.engine.backend_name(),
                    expected,
                    "{english}, {call} call"
                );
            }
        }
    }

    #[test]
    fn a_one_language_model_that_is_missing_stays_chosen_so_a_call_reports_it() {
        let file = file("[stt]\nbackend = \"tinyasr\"\n");

        let loaded =
            SystemTranscriptionConfig::load(&file, &"fa".parse().unwrap(), &test_home()).unwrap();

        assert_eq!(loaded.engine.backend_name(), backend::TINYASR);
    }

    #[test]
    fn an_own_system_transcription_backend_outranks_the_stt_table() {
        let file = file(
            "[stt]\nbackend = \"whisper\"\n[transcription]\nbackend = \"parakeet\"\nmodel = \"~/models/tdt\"\n",
        );

        let system_transcription =
            for_calls(&file, &test_home()).expect("the transcription table must win");

        assert_eq!(
            system_transcription.engine,
            SystemTranscriptionEngine::new(SttConfig::Parakeet {
                model_directory: PathBuf::from("/home/user/models/tdt"),
                device: SttDevice::Cpu,
            })
            .unwrap()
        );
    }

    #[test]
    fn the_defaults_load_and_match_what_code_does_without_them() {
        let home = Path::new("/home/user");
        let defaults = Loaded::parse(&aria_settings::testing::defaults_text(), home)
            .expect("every default is valid")
            .into_settings();
        let empty = file("");
        let home_dir = home.to_path_buf();

        assert_eq!(
            DictationConfig::load(&defaults, &home_dir, None, SttDevice::Cpu),
            DictationConfig::load(&empty, &home_dir, None, SttDevice::Cpu)
        );
        assert_eq!(
            TtsConfig::load(&defaults, &home_dir),
            TtsConfig::load(&empty, &home_dir)
        );
        assert_eq!(
            SpeakerConfig::load(&defaults.speaker, &home_dir),
            SpeakerConfig::load(&empty.speaker, &home_dir)
        );
        assert_eq!(
            for_calls(&defaults, &home_dir).unwrap(),
            for_calls(&empty, &home_dir).unwrap()
        );
    }

    #[test]
    fn engine_names_match_what_the_engines_declare() {
        assert_eq!(backend::WHISPER, aria_stt::whisper::NAME);
        assert_eq!(backend::WHISPER_CANDLE, aria_stt::whisper_candle::NAME);
        assert_eq!(backend::PARAKEET, aria_stt::parakeet::NAME);
        assert_eq!(backend::MOONSHINE, aria_stt::moonshine::NAME);
        assert_eq!(backend::NEMOTRON, aria_stt::nemotron::NAME);
        assert_eq!(backend::COHERE, aria_stt::cohere::NAME);
        assert_eq!(backend::TINYASR, aria_stt::tinyasr::NAME);
        #[cfg(not(target_os = "ios"))]
        assert_eq!(backend::PARAKEET_MLX, aria_stt::parakeet_mlx::NAME);
        assert_eq!(tts_backend::KOKORO, aria_tts::kokoro::NAME);
        assert_eq!(tts_backend::QWEN, aria_tts::qwen::NAME);
        assert_eq!(tts_backend::SYSTEM, aria_tts::system::NAME);
    }
}
