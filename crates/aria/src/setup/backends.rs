//! The choices setup offers, and what this machine can run.

use std::path::Path;

use aria_kit::transcription::{Language, Languages, SpeechModel};
use aria_settings::config::{backend, model_folder, models_dir, tts_backend};
use aria_voice::config::{DEFAULT_PARAKEET_MLX_MODEL, SttConfig};

use super::SetupError;
use super::assets::{self, Asset};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Ready,
    /// Pickable, but setup cannot make it work by itself.
    Missing {
        fix: String,
    },
    /// Not pickable on this host.
    Unsupported {
        why: &'static str,
    },
}

/// One engine as setup offers it: what settings.toml calls it, what a person
/// sees, and whether this host can run it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub key: &'static str,
    pub label: &'static str,
    pub availability: Availability,
    /// Exactly one choice per family. The configured one wins, even with
    /// its model missing: that is a fix to show, not a reason to choose for
    /// the user. Otherwise the one unset settings run, if ready; else the
    /// first that is ready, else the first listed.
    pub default: bool,
    pub model: ModelSource,
}

impl Choice {
    /// Whether it can be set in place: it runs here, and its model is one setup
    /// downloads, one it found, or none.
    pub fn settable(&self) -> bool {
        self.availability == Availability::Ready && self.model != ModelSource::FetchedOnFirstUse
    }
}

pub(super) fn choices<B: Backend>(current: Option<&str>, host: &Host) -> Vec<Choice> {
    let mut choices: Vec<Choice> = B::ALL
        .iter()
        .map(|backend| Choice {
            key: backend.key(),
            label: backend.label(),
            availability: backend.availability(host),
            default: false,
            model: backend.model(),
        })
        .collect();
    let default = choices
        .iter()
        .position(|choice| {
            Some(choice.key) == current
                && !matches!(choice.availability, Availability::Unsupported { .. })
        })
        .or_else(|| {
            choices.iter().position(|choice| {
                choice.key == B::DEFAULT && choice.availability == Availability::Ready
            })
        })
        .or_else(|| {
            choices
                .iter()
                .position(|choice| choice.availability == Availability::Ready)
        })
        .unwrap_or(0);
    choices[default].default = true;
    choices
}

/// What is known about this machine before any question is asked.
pub(super) struct Host {
    pub(super) macos: bool,
    pub(super) system_voice: Availability,
    pub(super) tiny_asr: Availability,
}

impl Host {
    pub(super) fn probe(home: &Path) -> Self {
        Self {
            macos: cfg!(target_os = "macos"),
            system_voice: match aria_tts::system::SystemVoice::new() {
                Ok(_) => Availability::Ready,
                Err(error) => Availability::Missing {
                    fix: error.to_string(),
                },
            },
            tiny_asr: tiny_asr(home),
        }
    }

    #[cfg(test)]
    pub(super) fn mac() -> Self {
        Self {
            macos: true,
            system_voice: Availability::Ready,
            tiny_asr: tiny_asr(Path::new("/nonexistent")),
        }
    }
}

/// Ready once the folder Aria loads by default holds a whole model for the
/// language `SpeechModel` declares.
pub(super) fn tiny_asr(home: &Path) -> Availability {
    let config = SttConfig::TinyAsr {
        model_directory: models_dir(home).join(model_folder::TINYASR),
    };
    let declared = Stt::TinyAsr.speech_model().languages.codes;
    let found = aria_voice::stt::check_model(&config).is_ok()
        && declared.iter().all(|code| {
            code.parse()
                .is_ok_and(|language| aria_voice::stt::check_language(&config, &language).is_ok())
        });
    if found {
        return Availability::Ready;
    }
    Availability::Missing {
        fix: "make sure stt.model names a TinyASR export and stt.language its language".to_owned(),
    }
}

/// Where an engine's model comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    Downloads(&'static [Asset]),
    /// The engine fetches its model itself, so setup cannot tell its size.
    FetchedOnFirstUse,
    BuiltIn,
    /// The user brings the model. Setup has none to download.
    Supplied,
}

impl ModelSource {
    pub(super) fn assets(self) -> &'static [Asset] {
        match self {
            Self::Downloads(assets) => assets,
            Self::FetchedOnFirstUse | Self::BuiltIn | Self::Supplied => &[],
        }
    }
}

/// One family of interchangeable engines the user picks from.
pub(super) trait Backend: Copy + Eq + 'static {
    const TITLE: &'static str;
    const ALL: &'static [Self];
    const DEFAULT: &'static str;
    /// The value written to settings.toml.
    fn key(self) -> &'static str;
    fn label(self) -> &'static str;
    fn availability(self, host: &Host) -> Availability;
    fn model(self) -> ModelSource;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stt {
    Whisper,
    WhisperCandle,
    Parakeet,
    Moonshine,
    Nemotron,
    Cohere,
    ParakeetMlx,
    TinyAsr,
}

impl Backend for Stt {
    const TITLE: &'static str = "Speech model";
    const ALL: &'static [Self] = &[
        Self::Parakeet,
        Self::Whisper,
        Self::WhisperCandle,
        Self::Moonshine,
        Self::Nemotron,
        Self::Cohere,
        Self::ParakeetMlx,
        Self::TinyAsr,
    ];
    const DEFAULT: &'static str = backend::DEFAULT;

    fn key(self) -> &'static str {
        match self {
            Self::Whisper => backend::WHISPER,
            Self::WhisperCandle => backend::WHISPER_CANDLE,
            Self::Parakeet => backend::PARAKEET,
            Self::Moonshine => backend::MOONSHINE,
            Self::Nemotron => backend::NEMOTRON,
            Self::Cohere => backend::COHERE,
            Self::ParakeetMlx => backend::PARAKEET_MLX,
            Self::TinyAsr => backend::TINYASR,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Whisper => "Whisper Turbo",
            Self::WhisperCandle => "Whisper Tiny",
            Self::Parakeet => "Parakeet",
            Self::Moonshine => "Moonshine",
            Self::Nemotron => "Nemotron",
            Self::Cohere => "Cohere Transcribe",
            Self::ParakeetMlx => "Parakeet (MLX)",
            Self::TinyAsr => "TinyASR",
        }
    }

    fn availability(self, host: &Host) -> Availability {
        match self {
            Self::Whisper
            | Self::WhisperCandle
            | Self::Parakeet
            | Self::Moonshine
            | Self::Nemotron
            | Self::Cohere => Availability::Ready,
            Self::ParakeetMlx if !host.macos => Availability::Unsupported {
                why: "needs macOS (MLX)",
            },
            Self::ParakeetMlx => Availability::Missing {
                fix: "set stt.interpreter to a Python with parakeet-mlx".to_owned(),
            },
            Self::TinyAsr => host.tiny_asr.clone(),
        }
    }

    fn model(self) -> ModelSource {
        match self {
            Self::Whisper => ModelSource::Downloads(&[assets::WHISPER]),
            Self::WhisperCandle => ModelSource::Downloads(&[assets::WHISPER_CANDLE]),
            Self::Parakeet => ModelSource::Downloads(&[assets::PARAKEET]),
            Self::Moonshine => ModelSource::Downloads(&[assets::MOONSHINE]),
            Self::Nemotron => ModelSource::Downloads(&[assets::NEMOTRON]),
            Self::Cohere => ModelSource::Downloads(&[assets::COHERE]),
            // The sidecar downloads the model into its own Hugging Face cache.
            Self::ParakeetMlx => ModelSource::FetchedOnFirstUse,
            Self::TinyAsr => ModelSource::Supplied,
        }
    }
}

impl Stt {
    fn named(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|stt| stt.key() == key)
    }

    fn speech_model(self) -> SpeechModel {
        match self {
            Self::Whisper => aria_stt::whisper::MODEL,
            Self::WhisperCandle => aria_stt::whisper_candle::MODEL,
            Self::Parakeet => aria_stt::parakeet::MODEL,
            Self::Moonshine => aria_stt::moonshine::MODEL,
            Self::Nemotron => aria_stt::nemotron::MODEL,
            Self::Cohere => aria_stt::cohere::MODEL,
            Self::ParakeetMlx => aria_stt::parakeet_mlx::MODEL,
            Self::TinyAsr => aria_stt::tinyasr::MODEL,
        }
    }
}

/// The languages `engine` hears better than every other model here, where
/// Aria measured it.
pub(super) fn preferred_languages(engine: &str) -> &'static [&'static str] {
    match Stt::named(engine) {
        Some(Stt::TinyAsr) => aria_stt::tinyasr::MODEL.languages.codes,
        _ => &[],
    }
}

pub(super) fn shipped_languages(engine: &str) -> Option<Languages> {
    Stt::named(engine).map(|stt| stt.speech_model().languages)
}

/// Whether the settings name a model of the person's own, and not the one setup
/// downloads.
pub(super) fn loads_own_model(stt: &aria_settings::Stt, home: &Path) -> bool {
    let Some(model) = stt.model.as_deref() else {
        return false;
    };
    let engine = Stt::named(aria_settings::config::stt_engine(stt));
    // Its model is a Hugging Face repo, and setup downloads nothing for it.
    if engine == Some(Stt::ParakeetMlx) {
        return model != DEFAULT_PARAKEET_MLX_MODEL;
    }
    let models = models_dir(home);
    !engine.is_some_and(|stt| {
        stt.model()
            .assets()
            .iter()
            .any(|asset| assets::destination(&models, asset, Path::new(model)))
    })
}

/// Every engine takes `auto`.
pub(super) fn check_shipped_language(engine: &str, language: &Language) -> Result<(), SetupError> {
    let (Some(stt), Language::Specific(code)) = (Stt::named(engine), language) else {
        return Ok(());
    };
    if stt.speech_model().languages.contains(code) {
        return Ok(());
    }
    Err(SetupError::LanguageUnsupported {
        model: stt.label(),
        language: code.as_str().to_owned(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tts {
    System,
    Kokoro,
    Qwen,
}

impl Backend for Tts {
    const TITLE: &'static str = "Text to speech";
    const ALL: &'static [Self] = &[Self::System, Self::Kokoro, Self::Qwen];
    const DEFAULT: &'static str = tts_backend::DEFAULT;

    fn key(self) -> &'static str {
        match self {
            Self::System => tts_backend::SYSTEM,
            Self::Kokoro => tts_backend::KOKORO,
            Self::Qwen => tts_backend::QWEN,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::System => "System voice (say / espeak)",
            Self::Kokoro => "Kokoro",
            Self::Qwen => "Qwen3 TTS",
        }
    }

    fn availability(self, host: &Host) -> Availability {
        match self {
            Self::System => host.system_voice.clone(),
            Self::Kokoro | Self::Qwen => Availability::Ready,
        }
    }

    fn model(self) -> ModelSource {
        match self {
            Self::System => ModelSource::BuiltIn,
            Self::Kokoro => ModelSource::Downloads(&[assets::KOKORO]),
            Self::Qwen => ModelSource::Downloads(&[assets::QWEN]),
        }
    }
}

#[cfg(test)]
mod tests {
    use aria_kit::synthesis::Engine as _;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::primitives::error_chain;
    use aria_settings::SettingsFile;
    use aria_voice::config::{self, DictationConfig, TtsBackend, TtsConfig, TtsModel};

    #[test]
    fn an_engine_downloads_the_model_whose_languages_it_lists() {
        for stt in Stt::ALL {
            let downloads: Vec<_> = stt
                .model()
                .assets()
                .iter()
                .flat_map(Asset::files)
                .map(|(_, file)| *file)
                .collect();
            assert_eq!(downloads, stt.speech_model().files, "{}", stt.key());
        }
    }

    #[test]
    fn only_another_mlx_repo_is_the_persons_own_model() {
        for (model, own) in [
            (DEFAULT_PARAKEET_MLX_MODEL, false),
            ("someone/parakeet-ja", true),
        ] {
            let file = aria_settings::testing::file(&format!(
                "[stt]\nbackend = \"parakeet-mlx\"\ninterpreter = \"/usr/bin/python3\"\nmodel = \"{model}\"\n"
            ));
            let home = Path::new("/home/someone");
            assert_eq!(loads_own_model(&file.stt, home), own, "{model}");
        }
    }

    #[test]
    fn every_model_lands_where_the_daemon_loads_it() {
        let home = Path::new("/home/someone");
        let models_dir = aria_settings::config::models_dir(home);
        let engines = Stt::ALL
            .iter()
            .filter(|stt| stt.model() != ModelSource::Supplied)
            .map(|stt| (config::Section::Stt, stt.key(), stt.model().assets()))
            .chain(
                Tts::ALL
                    .iter()
                    .map(|tts| (config::Section::Tts, tts.key(), tts.model().assets())),
            );
        for (section, key, assets) in engines {
            let required = match key {
                backend::PARAKEET_MLX => "interpreter = \"/usr/bin/python3\"\n",
                _ => "",
            };
            let file = aria_settings::testing::file(&format!(
                "[{section}]\nbackend = \"{key}\"\n{required}"
            ));
            let loaded: Vec<_> = config::loaded_models(&file, home)
                .into_iter()
                .filter(|model| model.section == section)
                .collect();
            assert_eq!(assets.is_empty(), loaded.is_empty(), "{key}");
            for model in loaded {
                let lands = assets
                    .iter()
                    .any(|asset| assets::destination(&models_dir, asset, &model.path));
                assert!(
                    lands,
                    "{key} downloads nothing into {}",
                    model.path.display()
                );
            }
        }
    }

    /// A home whose settings pick `backend` in `section` and whose models
    /// directory holds every file setup downloads for it.
    fn home_with_downloads(section: &str, backend: &str, assets: &[Asset]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let aria = home.path().join(".aria");
        fs::create_dir_all(&aria).unwrap();
        fs::write(
            aria.join("settings.toml"),
            format!("[{section}]\nbackend = \"{backend}\"\n"),
        )
        .unwrap();
        let models_dir = aria_settings::config::models_dir(home.path());
        for (relative, _) in assets.iter().flat_map(Asset::files) {
            // Engine checks refuse anything group- or world-writable, which
            // a loose umask would otherwise leave behind.
            let file = models_dir.join(relative);
            let folder = file.parent().unwrap();
            fs::create_dir_all(folder).unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
            fs::write(&file, b"").unwrap();
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        }
        home
    }

    #[test]
    fn a_fresh_download_passes_the_engine_check() {
        for stt in Stt::ALL
            .iter()
            .filter(|stt| !stt.model().assets().is_empty())
        {
            let home = home_with_downloads("stt", stt.key(), stt.model().assets());
            let home_dir = home.path().to_path_buf();
            let aria_voice::config::SttBackend::Local(engine) = DictationConfig::load(
                &aria_settings::load(&home_dir).unwrap(),
                &home_dir,
                None,
                config::SttDevice::Cpu,
            )
            .stt
            else {
                panic!("{} is a local engine", stt.key());
            };
            if let Err(error) = aria_voice::stt::check_model(&engine) {
                panic!("{}: {}", stt.key(), error_chain(&error));
            }
        }
        for tts in Tts::ALL
            .iter()
            .filter(|tts| !tts.model().assets().is_empty())
        {
            let home = home_with_downloads("tts", tts.key(), tts.model().assets());
            let home_dir = home.path().to_path_buf();
            let settings = aria_settings::load(&home_dir).unwrap();
            let checked = match TtsConfig::load(&settings, &home_dir).backend {
                TtsBackend::Model(TtsModel::Kokoro { model, voices }) => {
                    aria_tts::kokoro::Kokoro::check_from(&aria_tts::kokoro::Config {
                        model,
                        voices,
                    })
                }
                TtsBackend::Model(TtsModel::Qwen {
                    model_dir,
                    tokenizer_dir,
                }) => aria_tts::qwen::Qwen::check_from(&aria_tts::qwen::model_files::Config {
                    model_dir,
                    speech_tokenizer_dir: tokenizer_dir,
                }),
                TtsBackend::System => panic!("the system voice downloads nothing"),
            };
            if let Err(error) = checked {
                panic!("{}: {}", tts.key(), error_chain(&error));
            }
        }
    }

    #[test]
    fn setup_defaults_to_the_engines_an_unset_config_runs() {
        let host = Host::mac();
        let default = |choices: Vec<Choice>| choices.into_iter().find(|choice| choice.default);
        let unset = SettingsFile::default();

        assert_eq!(
            default(choices::<Stt>(None, &host)).map(|choice| choice.key),
            Some(aria_settings::config::stt_engine(&unset.stt))
        );
        assert_eq!(
            default(choices::<Tts>(None, &host)).map(|choice| choice.key),
            Some(unset.tts.backend.as_deref().unwrap_or(tts_backend::DEFAULT))
        );
    }

    #[test]
    fn mlx_needs_macos() {
        let host = Host {
            macos: false,
            ..Host::mac()
        };

        assert!(matches!(
            Stt::ParakeetMlx.availability(&host),
            Availability::Unsupported { .. }
        ));
    }

    #[test]
    fn a_missing_system_voice_changes_only_an_unconfigured_default() {
        let host = Host {
            system_voice: Availability::Missing {
                fix: "install the system voice".to_owned(),
            },
            ..Host::mac()
        };
        let default = |current| {
            choices::<Tts>(current, &host)
                .into_iter()
                .find(|choice| choice.default)
                .unwrap()
                .key
        };

        assert_eq!(default(None), "kokoro");
        assert_eq!(default(Some("system")), "system");
    }

    #[test]
    fn an_engine_is_settable_in_place_only_when_setup_can_fetch_it() {
        let stt = choices::<Stt>(None, &Host::mac());
        let settable = |key: &str| {
            stt.iter()
                .find(|choice| choice.key == key)
                .unwrap()
                .settable()
        };

        assert!(settable(backend::MOONSHINE));
        assert!(!settable(backend::PARAKEET_MLX), "it fetches its own model");
    }

    #[test]
    fn a_supplied_model_is_settable_once_its_folder_holds_its_language() {
        let settable = |home: &Path| {
            let host = Host {
                tiny_asr: tiny_asr(home),
                ..Host::mac()
            };
            choices::<Stt>(None, &host)
                .iter()
                .any(|choice| choice.key == backend::TINYASR && choice.settable())
        };
        let home = tempfile::tempdir().unwrap();
        assert!(!settable(home.path()), "no folder");

        crate::setup::testing::with_tiny_asr(home.path(), "fa");
        assert!(settable(home.path()));

        crate::setup::testing::with_tiny_asr(home.path(), "ar");
        assert!(!settable(home.path()), "another language");

        crate::setup::testing::with_tiny_asr(home.path(), "fa");
        let folder = models_dir(home.path()).join(model_folder::TINYASR);
        fs::remove_file(folder.join("joiner.onnx")).unwrap();
        assert!(!settable(home.path()), "half a copy");
    }
}
