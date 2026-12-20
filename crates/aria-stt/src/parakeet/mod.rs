//! In-process recognition through the Parakeet TDT ONNX bindings.
//!
//! ```no_run
//! use aria_stt::{parakeet::{Device, Parakeet}, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::streaming(Parakeet::load("model", Device::Cpu)?)
//!     .with(RemoveHesitations)
//!     .with(VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?);
//! let mut session = Session::microphone(&transcription, &Language::Automatic)?;
//!
//! // Committed words arrive as you speak and are never revised.
//! while let Some(words) = session.next_finalized()? {
//!     print!("{}", words.as_str());
//! }
//!
//! let transcript = session.finish()?;
//! # Ok(())
//! # }
//! ```
//!
//! For audio you already hold, [`crate::Transcription::transcribe_file`] decodes a
//! WAV in one call. Streaming runs at [`CADENCE`].

use std::path::PathBuf;
use std::sync::Mutex;

#[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
use parakeet_rs::ExecutionProvider;
use parakeet_rs::{ExecutionConfig, ParakeetTDT, TimedToken, TimestampMode, Transcriber as _};

use aria_kit::audio::{CANONICAL_SAMPLE_RATE, CHANNELS};
use aria_kit::backend::onnx::{environment, without_environment_providers};
use aria_kit::backend::{BackendError, ModelDownload, Unpack};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    Cadence, Engine, FavoredWords, Hypothesis, Language, Recognizer, Stream, StreamingEngine,
    TimedWord, TranscriptionError, WindowOpening, check_cancelled, validate_model_directory,
    word_timings,
};

/// Names this engine under `stt.backend` and in its own errors.
pub const NAME: &str = "parakeet";

/// Where one of the model's graphs runs. Gpu means WebGPU (Metal), which needs
/// macOS and the `parakeet-gpu` feature; without them a load refuses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Cpu,
    Gpu,
}

impl Device {
    /// Whether this build can run a graph here, so a caller can pick a device
    /// a load won't refuse.
    pub const fn is_supported(self) -> bool {
        match self {
            Self::Cpu => true,
            Self::Gpu => cfg!(all(target_os = "macos", feature = "parakeet-gpu")),
        }
    }
}

const BACKEND: &str = NAME;
const VOCABULARY_FILE: &str = "vocab.txt";

/// TDT 0.6B v3 with 8-bit weight-only encoder weights. parakeet-rs finds the
/// encoder and decoder among several export names, int8 included, so a load
/// requires only the vocabulary by name.
pub const MODEL: &[ModelDownload] = &[
    ModelDownload {
        file_name: "encoder-model.onnx",
        url: "https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8/resolve/44ef7e9063e8ceeeaefae3816a75c03c608b310e/encoder-model.onnx",
        bytes: 879_150,
        sha256: "4f04458dbde6d477c578de713e378243434b5ec86b17685a286228ce135a030f",
        unpack: Unpack::Plain,
    },
    ModelDownload {
        file_name: "encoder-model.onnx.data",
        url: "https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8/resolve/44ef7e9063e8ceeeaefae3816a75c03c608b310e/encoder-model.onnx.data",
        bytes: 727_875_584,
        sha256: "0f8c836fa75185c81cd2a73998209f3119600e13c8f66b217c94d1214c463f84",
        unpack: Unpack::Plain,
    },
    ModelDownload {
        file_name: "decoder_joint-model.onnx",
        url: "https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8/resolve/44ef7e9063e8ceeeaefae3816a75c03c608b310e/decoder_joint-model.onnx",
        bytes: 7_806,
        sha256: "ab92b80a47ed601b277584827fffcc465fd3bc1187593568aeeaa05ed70ff710",
        unpack: Unpack::Plain,
    },
    ModelDownload {
        file_name: "decoder_joint-model.onnx.data",
        url: "https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8/resolve/44ef7e9063e8ceeeaefae3816a75c03c608b310e/decoder_joint-model.onnx.data",
        bytes: 72_514_072,
        sha256: "c1406230ff7c2a69580f60024b2f72d2264fbde844ab097d94b13676010503e4",
        unpack: Unpack::Plain,
    },
    ModelDownload {
        file_name: VOCABULARY_FILE,
        url: "https://huggingface.co/FarhadShabani/parakeet-tdt-0.6b-v3-onnx-w8/resolve/44ef7e9063e8ceeeaefae3816a75c03c608b310e/vocab.txt",
        bytes: 93_939,
        sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
        unpack: Unpack::Plain,
    },
];

/// A word commits when two decodes of the growing buffer agree on it.
/// The twenty-second cap bounds re-decode cost.
pub const CADENCE: Cadence = Cadence::from_millis(500, 20000);

// Higher values cause long lists to substitute similar-sounding ordinary words.
const FAVOR_STRENGTH: f32 = 1.0;
const MAX_FAVORED_WORDS: usize = 1_000;

pub struct Parakeet {
    model: Mutex<ParakeetModel>,
    available_languages: Vec<&'static str>,
}

struct ParakeetModel {
    decoder: Box<ParakeetTDT>,
    hotwords: AppliedHotwords,
    language: AppliedLanguage,
}

struct AppliedLanguage {
    applied: Language,
}

impl Default for AppliedLanguage {
    fn default() -> Self {
        Self {
            applied: Language::Automatic,
        }
    }
}

impl AppliedLanguage {
    // Skip unchanged languages because `set_target_lang` scans the full model vocabulary.
    fn apply<E>(
        &mut self,
        language: &Language,
        set: impl FnOnce(&str) -> Result<(), E>,
    ) -> Result<(), E> {
        if &self.applied == language {
            return Ok(());
        }
        set(language.as_str())?;
        self.applied = language.clone();
        Ok(())
    }
}

#[derive(Default)]
struct AppliedHotwords {
    applied: Vec<String>,
}

impl AppliedHotwords {
    // Skip unchanged lists because `set_hotwords` scans the full model vocabulary.
    fn next_phrases<'a>(&mut self, words: &'a FavoredWords) -> Option<Vec<&'a str>> {
        if words.iter().nth(MAX_FAVORED_WORDS).is_some() {
            if self.applied.is_empty() {
                return None;
            }
            self.applied.clear();
            return Some(Vec::new());
        }
        // Partial windows can complete symbol-joined names before the speaker
        // says the suffix, so leave them to spelling correction.
        let eligible = |word: &&str| {
            word.chars()
                .all(|c| c.is_alphanumeric() || c.is_whitespace())
        };
        if self
            .applied
            .iter()
            .map(String::as_str)
            .eq(words.iter().filter(eligible))
        {
            return None;
        }
        let phrases: Vec<&str> = words.iter().filter(eligible).collect();
        self.applied = phrases.iter().map(|&phrase| phrase.to_owned()).collect();
        Some(phrases)
    }
}

#[derive(Clone)]
pub struct ParakeetConfig {
    pub model_directory: PathBuf,
    /// Where the encoder runs.
    pub device: Device,
    /// Where the decoder and joint run.
    pub joint: Device,
}

impl ParakeetConfig {
    // The joint runs once per token on tiny tensors. On the GPU each call pays
    // a dispatch that costs more than the CPU spends computing it, so the joint
    // starts on the CPU whatever the encoder's device.
    pub fn new(model_directory: impl Into<PathBuf>, device: Device) -> Self {
        Self {
            model_directory: model_directory.into(),
            device,
            joint: Device::Cpu,
        }
    }
}

impl Parakeet {
    pub fn load(directory: impl Into<PathBuf>, device: Device) -> Result<Self, TranscriptionError> {
        Self::load_from(
            ParakeetConfig::new(directory, device),
            &CancelToken::never(),
        )
    }
}

impl Engine for Parakeet {
    const NAME: &'static str = NAME;
    const MODEL: &'static [ModelDownload] = MODEL;

    type Config = ParakeetConfig;

    fn check_from(config: &ParakeetConfig) -> Result<PathBuf, TranscriptionError> {
        validate_model_directory(config.model_directory.clone(), BACKEND, &[VOCABULARY_FILE])
    }

    fn load_from(config: ParakeetConfig, cancel: &CancelToken) -> Result<Self, TranscriptionError> {
        check_cancelled(cancel)?;
        let directory = Self::check_from(&config)?;

        let graphs = Graphs::from_config(&config)?;
        let load_error = |source: BackendError| TranscriptionError::Load {
            backend: BACKEND,
            model: directory.display().to_string(),
            source,
        };
        let environment =
            environment().map_err(|source| load_error(BackendError::engine(source)))?;
        let model = ParakeetTDT::from_pretrained_with_joint_config(
            &directory,
            Some(graphs.encoder.with_environment(environment.clone())),
            Some(graphs.joint.with_environment(environment)),
        )
        .map_err(|source| load_error(BackendError::engine(source)))?;
        check_cancelled(cancel)?;
        let available_languages = model.available_languages();
        Ok(Self {
            model: Mutex::new(ParakeetModel {
                decoder: Box::new(model),
                hotwords: AppliedHotwords::default(),
                language: AppliedLanguage::default(),
            }),
            available_languages,
        })
    }
}

impl StreamingEngine for Parakeet {
    // Measured: TDT returns no words for a third to half of the windows
    // that open inside speech, and about 2% of those that open on a lead-in.
    const STREAM: Stream = Stream::Agreement {
        cadence: CADENCE,
        opening: WindowOpening::OnLeadIn,
    };
}

impl Recognizer for Parakeet {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        supported_language(&self.available_languages, language)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        supported_language(&self.available_languages, language)?;
        let mut model = self
            .model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        check_cancelled(cancel)?;
        let ParakeetModel {
            decoder,
            language: applied,
            ..
        } = &mut *model;
        applied
            .apply(language, |code| decoder.set_target_lang(code))
            .map_err(|_| TranscriptionError::UnsupportedLanguage {
                backend: BACKEND,
                language: language.as_str().to_owned(),
            })?;
        let (text, tokens) = decode_window(decoder, samples)?;
        check_cancelled(cancel)?;
        let words = word_timings(tokens.iter().map(|token| {
            let timing = TimedWord {
                start: token.start,
                end: token.end,
            };
            (token.text.as_str(), timing)
        }));
        Ok(Hypothesis::with_words(text, words))
    }

    /// Accepts up to 1,000 entries and favors only phrases of letters, digits,
    /// and whitespace. A longer list clears the previous favored words.
    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        let mut model = self
            .model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        check_cancelled(cancel)?;
        if let Some(phrases) = model.hotwords.next_phrases(words) {
            model.decoder.set_hotwords(&phrases, FAVOR_STRENGTH);
        }
        check_cancelled(cancel)
    }
}

/// How each of the model's two graphs executes.
struct Graphs {
    encoder: ExecutionConfig,
    joint: ExecutionConfig,
}

impl Graphs {
    fn from_config(config: &ParakeetConfig) -> Result<Self, TranscriptionError> {
        Ok(Self {
            encoder: execution(config.device)?,
            joint: execution(config.joint)?,
        })
    }
}

// Use available CPU parallelism instead of the bindings' four-thread default.
fn execution(device: Device) -> Result<ExecutionConfig, TranscriptionError> {
    let threads = std::thread::available_parallelism().map_or(4, usize::from);
    let config = ExecutionConfig::new()
        .with_intra_threads(threads)
        .with_custom_configure(without_environment_providers);
    match device {
        Device::Cpu => Ok(config),
        #[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
        Device::Gpu => Ok(config.with_execution_provider(ExecutionProvider::WebGPU)),
        #[cfg(not(all(target_os = "macos", feature = "parakeet-gpu")))]
        Device::Gpu => Err(TranscriptionError::UnsupportedDevice { backend: BACKEND }),
    }
}

fn supported_language(available: &[&str], language: &Language) -> Result<(), TranscriptionError> {
    let Language::Specific(code) = language else {
        return Ok(());
    };
    if code
        .as_str()
        .split('-')
        .next()
        .is_some_and(|primary| available.contains(&primary))
    {
        return Ok(());
    }
    Err(TranscriptionError::UnsupportedLanguage {
        backend: BACKEND,
        language: code.as_str().to_owned(),
    })
}

/// What one window said. The bindings decode owned samples, so the window is
/// copied out of the recording. Token mode keeps the text identical to an
/// untimed decode — word mode would rebuild it.
fn decode_window(
    model: &mut ParakeetTDT,
    window: &[f32],
) -> Result<(String, Vec<TimedToken>), TranscriptionError> {
    model
        .transcribe_samples(
            window.to_vec(),
            CANONICAL_SAMPLE_RATE,
            CHANNELS,
            Some(TimestampMode::Tokens),
        )
        .map(|decoded| (decoded.text, decoded.tokens))
        .map_err(|source| TranscriptionError::Inference {
            backend: BACKEND,
            source: BackendError::engine(source),
        })
}

#[cfg(test)]
mod tests {
    use aria_kit::transcription::LanguageCode;

    use super::*;

    #[test]
    fn supported_language_accepts_listed_codes_and_region_subtags() {
        let multilingual = ["de", "en", "ru", "auto"];
        let english_only = ["en", "auto"];
        let en_us = Language::Specific(LanguageCode::new("en-US").expect("valid code"));
        let ru = Language::Specific(LanguageCode::new("ru").expect("valid code"));
        let ja = Language::Specific(LanguageCode::new("ja").expect("valid code"));

        assert!(supported_language(&multilingual, &Language::Automatic).is_ok());
        assert!(supported_language(&multilingual, &en_us).is_ok());
        assert!(supported_language(&multilingual, &ru).is_ok());
        assert!(matches!(
            supported_language(&multilingual, &ja),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "ja"
        ));
        assert!(supported_language(&english_only, &en_us).is_ok());
        assert!(matches!(
            supported_language(&english_only, &ru),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "ru"
        ));
    }

    #[test]
    fn language_reaches_the_model_only_when_it_changes() {
        let mut applied = AppliedLanguage::default();
        let mut calls = Vec::new();
        let english = Language::Specific(LanguageCode::english());
        let russian = Language::Specific(LanguageCode::new("ru").expect("valid code"));

        applied
            .apply::<()>(&Language::Automatic, |code| {
                calls.push(code.to_owned());
                Ok(())
            })
            .unwrap();
        applied
            .apply::<()>(&english, |code| {
                calls.push(code.to_owned());
                Ok(())
            })
            .unwrap();
        applied
            .apply::<()>(&english, |code| {
                calls.push(code.to_owned());
                Ok(())
            })
            .unwrap();
        let failed = applied.apply(&russian, |_| Err("unsupported"));
        assert!(failed.is_err());
        applied
            .apply::<()>(&russian, |code| {
                calls.push(code.to_owned());
                Ok(())
            })
            .unwrap();
        applied
            .apply::<()>(&Language::Automatic, |code| {
                calls.push(code.to_owned());
                Ok(())
            })
            .unwrap();

        assert_eq!(calls, vec!["en", "ru", "auto"]);
    }

    #[test]
    fn words_reach_the_model_only_when_they_change() {
        let mut hotwords = AppliedHotwords::default();
        let listed = FavoredWords::new(["Qwen", "tmux"]);

        assert_eq!(hotwords.next_phrases(&FavoredWords::default()), None);
        assert_eq!(hotwords.next_phrases(&listed), Some(vec!["Qwen", "tmux"]));
        assert_eq!(
            hotwords.next_phrases(&FavoredWords::new(["Qwen", "tmux"])),
            None
        );
        assert_eq!(
            hotwords.next_phrases(&FavoredWords::default()),
            Some(vec![])
        );
    }

    #[test]
    fn a_listed_suffix_cannot_decide_what_the_speaker_has_not_said_yet() {
        let mut hotwords = AppliedHotwords::default();
        let mixed = FavoredWords::new(["Qwen2", "alpha beta", "alpha.org", "alpha.com", "RMA-DM"]);

        assert_eq!(
            hotwords.next_phrases(&mixed),
            Some(vec!["Qwen2", "alpha beta"])
        );
        assert_eq!(
            hotwords.next_phrases(&FavoredWords::new(["alpha.org"])),
            Some(vec![])
        );
        assert_eq!(hotwords.next_phrases(&FavoredWords::new(["RMA-DM"])), None);
    }

    #[test]
    fn a_large_dictionary_clears_the_previous_boost_without_favoring_a_subset() {
        let mut hotwords = AppliedHotwords::default();
        let words = |n| FavoredWords::new((0..n).map(|i| format!("term{i}")));

        assert_eq!(
            hotwords.next_phrases(&words(1_000)).map(|p| p.len()),
            Some(1_000)
        );
        assert_eq!(hotwords.next_phrases(&words(1_001)), Some(vec![]));
        assert_eq!(hotwords.next_phrases(&words(1_002)), None);
        assert_eq!(hotwords.next_phrases(&words(1)), Some(vec!["term0"]));
    }

    #[test]
    fn a_new_config_keeps_the_joint_on_the_cpu() {
        let config = ParakeetConfig::new("/model", Device::Gpu);

        assert_eq!(config.joint, Device::Cpu);
    }

    #[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
    #[test]
    fn on_the_gpu_only_the_encoder_leaves_the_cpu() {
        let graphs = Graphs::from_config(&ParakeetConfig::new("/model", Device::Gpu))
            .expect("the gpu device should be supported");

        assert_eq!(graphs.encoder.execution_provider, ExecutionProvider::WebGPU);
        assert_eq!(graphs.joint.execution_provider, ExecutionProvider::Cpu);
    }

    #[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
    #[test]
    fn a_joint_set_to_the_gpu_runs_there() {
        let mut config = ParakeetConfig::new("/model", Device::Gpu);
        config.joint = Device::Gpu;
        let graphs = Graphs::from_config(&config).expect("the gpu device should be supported");

        assert_eq!(graphs.joint.execution_provider, ExecutionProvider::WebGPU);
    }

    #[test]
    fn a_device_is_supported_exactly_when_a_load_accepts_it() {
        for device in [Device::Cpu, Device::Gpu] {
            assert_eq!(
                device.is_supported(),
                execution(device).is_ok(),
                "{device:?}"
            );
        }
    }

    #[cfg(not(all(target_os = "macos", feature = "parakeet-gpu")))]
    #[test]
    fn a_gpu_joint_is_refused_without_gpu_support() {
        let mut config = ParakeetConfig::new("/model", Device::Cpu);
        config.joint = Device::Gpu;

        assert!(matches!(
            Graphs::from_config(&config),
            Err(TranscriptionError::UnsupportedDevice { .. })
        ));
    }

    #[test]
    fn cancelled_load_stops_before_model_validation() {
        let cancel = CancelToken::new();
        cancel.cancel();

        let outcome = Parakeet::load_from(
            ParakeetConfig::new("/nonexistent/model", Device::Cpu),
            &cancel,
        );

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
    }

    #[test]
    fn a_parakeet_directory_without_a_vocabulary_is_refused() {
        let directory = tempfile::TempDir::new().expect("test directory should be created");

        let error = Parakeet::check_from(&ParakeetConfig::new(directory.path(), Device::Cpu))
            .expect_err("parakeet needs a vocabulary");

        assert!(matches!(
            error,
            TranscriptionError::Model {
                source: aria_kit::backend::ModelError::Missing {
                    file: "vocab.txt",
                    ..
                },
                ..
            }
        ));
    }
}
