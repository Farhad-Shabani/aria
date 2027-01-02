//! Immutable configuration for Aria capabilities.

mod load;

use std::path::PathBuf;

use aria_kit::synthesis::{SpeakingRate, Voice};
use aria_kit::transcription::{Language, TranscriptionError};
use aria_settings::DictationTimeouts;
use aria_settings::config::{ConfigError, backend, tts_backend};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationConfig {
    pub capture: CaptureConfig,
    pub stt: SttBackend,
    pub stt_language: Language,
    pub dictation_timeouts: DictationTimeouts,
}

/// The engine a daemon builds, and what it falls back to if that fails.
#[derive(Debug, Clone, PartialEq)]
pub struct TtsConfig {
    pub backend: TtsBackend,
    pub fallback: TtsFallback,
}

/// What an utterance falls back to when its request names no voice or rate.
/// Live keys, so each utterance reads them anew.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechDefaults {
    /// `None` leaves the choice to the engine.
    pub voice: Option<Voice>,
    pub rate: SpeakingRate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsBackend {
    Model(TtsModel),
    System,
}

/// An engine that synthesizes PCM from model files on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsModel {
    Kokoro {
        model: PathBuf,
        voices: PathBuf,
    },
    Qwen {
        model_dir: PathBuf,
        tokenizer_dir: PathBuf,
    },
}

impl TtsBackend {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Model(model) => model.name(),
            Self::System => tts_backend::SYSTEM,
        }
    }
}

impl TtsModel {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Kokoro { .. } => tts_backend::KOKORO,
            Self::Qwen { .. } => tts_backend::QWEN,
        }
    }
}

/// What happens when the configured engine cannot be built: give up, or speak
/// through the platform voice instead. Decided once, when the engine is
/// built, never per utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsFallback {
    None,
    System,
}

/// Where recognition runs, for dictation and recordings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttBackend {
    Local(SttConfig),
    /// The paired server, or `None` before any pairing.
    Server(Option<PairingId>),
}

/// Which pairing a server engine is built for, opaque to everything but the
/// pairing that makes it. Re-pairing changes it even at the same address, so
/// an engine built on an older pairing is replaced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingId([u8; 32]);

impl PairingId {
    pub fn new(id: [u8; 32]) -> Self {
        Self(id)
    }
}

impl SttBackend {
    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Local(engine) => engine.backend_name(),
            Self::Server(_) => backend::SERVER,
        }
    }
}

/// System transcription: system-audio capture transcribed to a file. Loaded per Start,
/// never at daemon startup, so a broken transcription section blocks nothing else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemTranscriptionConfig {
    pub engine: SystemTranscriptionEngine,
}

/// An engine that recognizes a live stream. Only a config whose engine
/// streams becomes one, so holding it proves the engine streams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemTranscriptionEngine(SttConfig);

impl SystemTranscriptionEngine {
    pub(crate) fn new(config: SttConfig) -> Result<Self, ConfigError> {
        if crate::stt::streams(&config) {
            Ok(Self(config))
        } else {
            Err(ConfigError::SystemTranscriptionUnusableEngine(
                config.backend_name().to_owned(),
            ))
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.0.backend_name()
    }

    pub fn check_model(self, language: &Language) -> Result<(), TranscriptionError> {
        let engine = aria_stt::EngineConfig::try_from(self.0)?;
        engine.check()?;
        engine.check_language(language)
    }

    pub(crate) fn map_config(self, f: impl FnOnce(SttConfig) -> SttConfig) -> Self {
        Self(f(self.0))
    }

    pub(crate) fn config(&self) -> &SttConfig {
        &self.0
    }
}

/// Where the voice-embedding model and the enrolled profiles live. One
/// enrollment serves every feature that recognizes a speaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeakerConfig {
    pub model: PathBuf,
    /// Segmentation model path. If unavailable, system transcription labels per segment.
    pub segmentation_model: PathBuf,
    pub profiles_dir: PathBuf,
}

pub use load::{DEFAULT_PARAKEET_MLX_MODEL, LoadedModel, Section, loaded_models};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttConfig {
    Whisper {
        model: PathBuf,
    },
    WhisperCandle {
        model_directory: PathBuf,
    },
    Parakeet {
        model_directory: PathBuf,
        device: SttDevice,
    },
    Moonshine {
        model_directory: PathBuf,
    },
    Nemotron {
        model_directory: PathBuf,
    },
    Cohere {
        model_directory: PathBuf,
    },
    TinyAsr {
        model_directory: PathBuf,
    },
    ParakeetMlx {
        model: String,
        interpreter: PathBuf,
    },
}

impl SttConfig {
    /// `None` for parakeet-mlx, which fetches its model by name.
    pub fn model_path(self) -> Option<PathBuf> {
        match self {
            Self::Whisper { model, .. } => Some(model),
            Self::WhisperCandle {
                model_directory, ..
            }
            | Self::Parakeet {
                model_directory, ..
            }
            | Self::Moonshine { model_directory }
            | Self::Nemotron { model_directory }
            | Self::Cohere { model_directory }
            | Self::TinyAsr { model_directory } => Some(model_directory),
            Self::ParakeetMlx { .. } => None,
        }
    }

    pub fn for_backend(&self, backend: &str, home: &std::path::Path) -> Result<Self, ConfigError> {
        if self.backend_name() == backend {
            return Ok(self.clone());
        }
        load::stt_defaults(backend, home)
    }

    pub fn backend_name(&self) -> &'static str {
        match self {
            Self::Whisper { .. } => backend::WHISPER,
            Self::WhisperCandle { .. } => backend::WHISPER_CANDLE,
            Self::Parakeet { .. } => backend::PARAKEET,
            Self::Moonshine { .. } => backend::MOONSHINE,
            Self::Nemotron { .. } => backend::NEMOTRON,
            Self::Cohere { .. } => backend::COHERE,
            Self::TinyAsr { .. } => backend::TINYASR,
            Self::ParakeetMlx { .. } => backend::PARAKEET_MLX,
        }
    }
}

pub use aria_stt::parakeet::Device as SttDevice;

use aria_kit::audio::ReplayPace;

/// Audio source for dictation recording. `WavFile` replays a fixed recording and
/// exists for unattended benchmarking and testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureConfig {
    Microphone,
    WavFile { path: PathBuf, pace: ReplayPace },
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::load::stt_defaults;
    use super::*;

    #[test]
    fn retry_backend_keeps_matching_config_and_uses_other_engine_defaults() {
        let home = Path::new("/tmp/retry-config");
        let configured = SttConfig::Parakeet {
            model_directory: home.join("custom"),
            device: SttDevice::Cpu,
        };
        assert_eq!(
            configured.for_backend(backend::PARAKEET, home).unwrap(),
            configured
        );
        assert_eq!(
            configured.for_backend(backend::WHISPER, home).unwrap(),
            stt_defaults(backend::WHISPER, home).unwrap()
        );
        assert!(configured.for_backend(backend::PARAKEET_MLX, home).is_err());
    }

    #[test]
    fn mac_audio_admits_only_an_engine_that_streams() {
        let whisper = SttConfig::Whisper {
            model: PathBuf::from("/models/whisper.bin"),
        };
        let tiny = SttConfig::WhisperCandle {
            model_directory: PathBuf::from("/models/tiny"),
        };

        assert!(SystemTranscriptionEngine::new(whisper).is_ok());
        assert!(matches!(
            SystemTranscriptionEngine::new(tiny),
            Err(ConfigError::SystemTranscriptionUnusableEngine(_))
        ));
    }
}
