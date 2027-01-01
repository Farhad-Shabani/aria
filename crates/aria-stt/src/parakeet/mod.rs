//! In-process recognition through the Parakeet TDT ONNX bindings.
//!
//! ```no_run
//! use aria_stt::{parakeet::{Device, Parakeet}, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::streaming(Parakeet::load("model", Device::Cpu)?)
//!     .with(RemoveHesitations)
//!     .with(VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?);
//! let mut session = Session::microphone(&transcription, &Language::ENGLISH)?;
//!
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

mod splice;
#[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
mod weights;

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

#[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
use parakeet_rs::ExecutionProvider;
use parakeet_rs::{DecodePair, ExecutionConfig, Hotwords, ParakeetTDT, TimedToken, TimestampMode};

use aria_kit::audio::{CANONICAL_SAMPLE_RATE, CHANNELS};
use aria_kit::backend::onnx::environment;
use aria_kit::backend::{BackendError, ModelDownload, Unpack};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    Cadence, Engine, FavoredWords, Hypothesis, Language, Recognizer, SpeechModel, Stream,
    StreamingEngine, TimedWord, TranscriptionError, WindowOpening, check_cancelled,
    validate_model_directory, word_timings,
};

use crate::execution::on_cpu;
use crate::windows;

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
const ENCODER_WEIGHTS_FILE: &str = "encoder-model.onnx.data";
const VOCABULARY_FILE: &str = "vocab.txt";

/// Parakeet Ultra (post-trained TDT 0.6B v3) with 8-bit weight-only encoder
/// weights. parakeet-rs finds the encoder and decoder among several export
/// names, int8 included, so a load requires only the vocabulary by name.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[
        ModelDownload {
            file_name: "encoder-model.onnx",
            url: "https://huggingface.co/FarhadShabani/parakeet-ultra-onnx-w8/resolve/b3427e74f45d5831eec15488cce066d3009961c3/encoder-model.optimized.onnx",
            bytes: 511_247,
            sha256: "d47d9d86a1a49e38f60f9b2c7b736d3f2e5fd7b0689eb6feff23edc12d7e92e1",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: ENCODER_WEIGHTS_FILE,
            url: "https://huggingface.co/FarhadShabani/parakeet-ultra-onnx-w8/resolve/b3427e74f45d5831eec15488cce066d3009961c3/encoder-model.onnx.data",
            bytes: 727_875_584,
            sha256: "b7520ea8b7d6f590553e219e0b45effe3a209f1198042db080ad87de08a4afc1",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: "decoder_joint-model.onnx",
            url: "https://huggingface.co/FarhadShabani/parakeet-ultra-onnx-w8/resolve/b3427e74f45d5831eec15488cce066d3009961c3/decoder_joint-model.onnx",
            bytes: 7_806,
            sha256: "ab92b80a47ed601b277584827fffcc465fd3bc1187593568aeeaa05ed70ff710",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: "decoder_joint-model.onnx.data",
            url: "https://huggingface.co/FarhadShabani/parakeet-ultra-onnx-w8/resolve/b3427e74f45d5831eec15488cce066d3009961c3/decoder_joint-model.onnx.data",
            bytes: 72_514_072,
            sha256: "5d6873a9bf49b704270a3e3dcc6c71090e1edd3248c6499b5d3cadd9f23dbcec",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: VOCABULARY_FILE,
            url: "https://huggingface.co/FarhadShabani/parakeet-ultra-onnx-w8/resolve/b3427e74f45d5831eec15488cce066d3009961c3/vocab.txt",
            bytes: 93_939,
            sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
            unpack: Unpack::Plain,
        },
    ],
    languages: crate::tdt_v3::LANGUAGES,
};

pub const CADENCE: Cadence = Cadence::from_millis(500, 20000);

// Higher values cause long lists to substitute similar-sounding ordinary words.
const FAVOR_STRENGTH: f32 = 1.0;
// Project names get more weight because each replacement must pass verification.
const PROJECT_FAVOR_STRENGTH: f32 = 1.5;
const MAX_FAVORED_WORDS: usize = 1_000;
const MAX_PROJECT_PHRASES: usize = 200;

pub struct Parakeet {
    model: Mutex<ParakeetModel>,
    languages: Vec<&'static str>,
    // Sharing the model lock would block delivery during inference.
    pending_favored: Mutex<Option<FavoredWords>>,
}

struct ParakeetModel {
    decoder: Box<ParakeetTDT>,
    hotwords: AppliedHotwords,
    language: Language,
}

impl ParakeetModel {
    fn recognize_window(
        &mut self,
        samples: &[f32],
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        let Self {
            decoder, hotwords, ..
        } = self;
        let encoded = decoder
            .encode_samples(samples.to_vec(), CANONICAL_SAMPLE_RATE, CHANNELS)
            .map_err(inference_error)?;
        check_cancelled(cancel)?;

        let personal = hotwords
            .personal_hotwords
            .as_ref()
            .map(|hw| (hw, FAVOR_STRENGTH));
        let mode = Some(TimestampMode::Tokens);
        let Some(boost) = hotwords.project_boost.as_ref() else {
            let plain = decoder
                .decode_encoded(&encoded, personal, mode)
                .map_err(inference_error)?;
            check_cancelled(cancel)?;
            return Ok(Hypothesis::with_words(
                plain.text,
                tokens_to_words(&plain.tokens),
            ));
        };

        let DecodePair { primary, secondary } = decoder
            .decode_encoded_pair(
                &encoded,
                personal,
                (&boost.hotwords, PROJECT_FAVOR_STRENGTH),
                mode,
            )
            .map_err(inference_error)?;
        check_cancelled(cancel)?;
        let primary_words = tokens_to_words(&primary.tokens);
        let Some(secondary) = secondary else {
            return Ok(Hypothesis::with_words(primary.text, primary_words));
        };
        let secondary_words = tokens_to_words(&secondary.tokens);

        let outcome = splice::apply(
            splice::Pass {
                text: &primary.text,
                words: &primary_words,
            },
            splice::Pass {
                text: &secondary.text,
                words: &secondary_words,
            },
            &boost.phrases,
        );
        let mut hypothesis = Hypothesis::with_words(outcome.text, outcome.words);
        if let Some(from) = outcome.provisional_from {
            hypothesis = hypothesis.with_provisional_from(from);
        }
        Ok(hypothesis)
    }
}

struct ProjectBoost {
    hotwords: Hotwords,
    phrases: Vec<splice::Phrase>,
}

#[derive(Default)]
struct AppliedHotwords {
    personal_list: Vec<String>,
    project_list: Vec<String>,
    personal_hotwords: Option<Hotwords>,
    project_boost: Option<ProjectBoost>,
}

impl AppliedHotwords {
    fn collect_eligible<'a>(incoming: impl Iterator<Item = &'a str>, cap: usize) -> Vec<&'a str> {
        let mut total = 0usize;
        let mut phrases = Vec::new();
        for word in incoming {
            total += 1;
            if total > cap {
                return Vec::new();
            }
            // A written filename can make the model predict its suffix too early.
            if word.chars().any(char::is_alphanumeric)
                && word
                    .chars()
                    .all(|c| c.is_alphanumeric() || c.is_whitespace())
            {
                phrases.push(word);
            }
        }
        phrases
    }

    // Rebuilding an unchanged list would scan the whole model vocabulary.
    fn changed(stored: &[String], phrases: &[&str]) -> bool {
        !stored
            .iter()
            .map(String::as_str)
            .eq(phrases.iter().copied())
    }

    fn next_personal<'a>(&self, words: &'a FavoredWords) -> Option<Vec<&'a str>> {
        let phrases = Self::collect_eligible(words.iter(), MAX_FAVORED_WORDS);
        Self::changed(&self.personal_list, &phrases).then_some(phrases)
    }

    fn next_project<'a>(&self, words: &'a FavoredWords, personal: &[&str]) -> Option<Vec<&'a str>> {
        let personal_folded: HashSet<String> = personal.iter().map(|w| w.to_lowercase()).collect();
        let phrases: Vec<&'a str> =
            Self::collect_eligible(words.project_iter(), MAX_PROJECT_PHRASES)
                .into_iter()
                .filter(|phrase| !personal_folded.contains(&phrase.to_lowercase()))
                .collect();
        Self::changed(&self.project_list, &phrases).then_some(phrases)
    }

    fn sync(&mut self, decoder: &ParakeetTDT, words: &FavoredWords) {
        let personal_update = self.next_personal(words);
        let personal_refs: Vec<&str> = match &personal_update {
            Some(list) => list.clone(),
            None => self.personal_list.iter().map(String::as_str).collect(),
        };
        let project_update = self.next_project(words, &personal_refs);

        if let Some(personal) = personal_update {
            let built = (!personal.is_empty()).then(|| decoder.build_hotwords(&personal));
            self.personal_hotwords = built.flatten();
            self.personal_list = personal.into_iter().map(str::to_owned).collect();
        }
        if let Some(project) = project_update {
            let phrases: Vec<splice::Phrase> = project
                .iter()
                .filter_map(|phrase| splice::Phrase::new(phrase))
                .collect();
            let boost = if phrases.is_empty() {
                None
            } else {
                decoder
                    .build_hotwords(&project)
                    .map(|hotwords| ProjectBoost { hotwords, phrases })
            };
            self.project_boost = boost;
            self.project_list = project.into_iter().map(str::to_owned).collect();
        }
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
    const MODEL: SpeechModel = MODEL;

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
        #[cfg(all(target_os = "macos", feature = "parakeet-gpu"))]
        let _held = (config.device == Device::Gpu).then(|| weights::HeldWeights::map(&directory));
        let model = ParakeetTDT::from_pretrained_with_joint_config(
            &directory,
            Some(graphs.encoder.with_environment(environment.clone())),
            Some(graphs.joint.with_environment(environment)),
        )
        .map_err(|source| load_error(BackendError::engine(source)))?;
        check_cancelled(cancel)?;
        let languages = model.available_languages();
        Ok(Self {
            model: Mutex::new(ParakeetModel {
                decoder: Box::new(model),
                hotwords: AppliedHotwords::default(),
                language: Language::Automatic,
            }),
            languages,
            pending_favored: Mutex::new(None),
        })
    }
}

/// Measured: TDT returns no words for a third to half of the windows that
/// open inside speech, and about 2% of those that open on a lead-in.
/// TDT can place the entire first word in the padding.
const OPENING: WindowOpening = WindowOpening::OnLeadIn {
    first_word_tolerance: Duration::from_millis(200),
};

impl StreamingEngine for Parakeet {
    const STREAM: Stream = Stream::Agreement {
        cadence: CADENCE,
        opening: OPENING,
        decodes_any_length: true,
    };
}

impl Recognizer for Parakeet {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        supported_language(&self.languages, language)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        supported_language(&self.languages, language)?;
        let mut model = self
            .model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        check_cancelled(cancel)?;
        let pending = self
            .pending_favored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(words) = pending {
            let ParakeetModel {
                decoder, hotwords, ..
            } = &mut *model;
            hotwords.sync(decoder, &words);
            check_cancelled(cancel)?;
        }
        // Skip unchanged languages because `set_target_lang` scans the full model vocabulary.
        if model.language != *language {
            model
                .decoder
                .set_target_lang(language.as_str())
                .map_err(|_| TranscriptionError::UnsupportedLanguage {
                    backend: BACKEND,
                    language: language.as_str().to_owned(),
                })?;
            model.language = language.clone();
        }
        windows::recognize(samples, OPENING, |window| {
            model.recognize_window(window, cancel)
        })
    }

    /// Queues both lists without waiting for inference. Each list has its own
    /// limit. Even ignored phrases with punctuation count toward it. Exceeding
    /// the limit disables the whole list.
    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        *self
            .pending_favored
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(words.clone());
        Ok(())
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

fn execution(device: Device) -> Result<ExecutionConfig, TranscriptionError> {
    let config = on_cpu();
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
    let primary = code.primary();
    if primary != Language::Automatic.as_str() && available.contains(&primary) {
        return Ok(());
    }
    Err(TranscriptionError::UnsupportedLanguage {
        backend: BACKEND,
        language: code.as_str().to_owned(),
    })
}

fn inference_error(source: impl std::error::Error + Send + Sync + 'static) -> TranscriptionError {
    TranscriptionError::Inference {
        backend: BACKEND,
        source: BackendError::engine(source),
    }
}

fn tokens_to_words(tokens: &[TimedToken]) -> Vec<TimedWord> {
    word_timings(tokens.iter().map(|token| {
        let timing = TimedWord {
            start: token.start,
            end: token.end,
        };
        (token.text.as_str(), timing)
    }))
}

#[cfg(test)]
mod tests {
    use aria_kit::transcription::LanguageCode;

    use super::*;

    #[test]
    #[ignore = "requires ARIA_TEST_PARAKEET_MODEL"]
    fn the_shipped_model_reports_the_languages_listed_for_it() {
        let directory =
            std::env::var("ARIA_TEST_PARAKEET_MODEL").expect("set ARIA_TEST_PARAKEET_MODEL");
        let model = Parakeet::load(directory, Device::Cpu).unwrap();

        let mut reported: Vec<_> = model
            .languages
            .iter()
            .map(AsRef::<str>::as_ref)
            .filter(|code| *code != "auto")
            .collect();
        reported.sort_unstable();
        assert_eq!(reported, MODEL.languages.codes);
    }

    #[test]
    fn supported_language_accepts_listed_codes_and_region_subtags() {
        let multilingual = ["de", "en", "ru", "auto"];
        let english_only = ["en", "auto"];
        let en_us = Language::Specific(LanguageCode::new("en-US").expect("valid code"));
        let ru = Language::Specific(LanguageCode::new("ru").expect("valid code"));
        let ja = Language::Specific(LanguageCode::new("ja").expect("valid code"));
        let auto_us = Language::Specific(LanguageCode::new("auto-US").expect("valid code"));

        assert!(supported_language(&multilingual, &Language::Automatic).is_ok());
        assert!(supported_language(&multilingual, &en_us).is_ok());
        assert!(supported_language(&multilingual, &ru).is_ok());
        assert!(matches!(
            supported_language(&multilingual, &ja),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "ja"
        ));
        assert!(matches!(
            supported_language(&multilingual, &auto_us),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "auto-us"
        ));
        assert!(supported_language(&english_only, &en_us).is_ok());
        assert!(matches!(
            supported_language(&english_only, &ru),
            Err(TranscriptionError::UnsupportedLanguage { backend, language })
                if backend == BACKEND && language == "ru"
        ));
    }

    #[test]
    fn words_reach_the_model_only_when_they_change() {
        let mut hotwords = AppliedHotwords::default();
        let listed = FavoredWords::new(["Qwen", "tmux"]);

        assert_eq!(hotwords.next_personal(&FavoredWords::default()), None);
        let first = hotwords.next_personal(&listed);
        assert_eq!(first, Some(vec!["Qwen", "tmux"]));
        hotwords.personal_list = first.unwrap().into_iter().map(str::to_owned).collect();

        assert_eq!(
            hotwords.next_personal(&FavoredWords::new(["Qwen", "tmux"])),
            None
        );
        assert_eq!(
            hotwords.next_personal(&FavoredWords::default()),
            Some(vec![])
        );
    }

    #[test]
    fn a_listed_suffix_cannot_decide_what_the_speaker_has_not_said_yet() {
        let mut hotwords = AppliedHotwords::default();
        let mixed = FavoredWords::new(["Qwen2", "alpha beta", "alpha.org", "alpha.com", "RMA-DM"]);

        let kept = hotwords.next_personal(&mixed).unwrap();
        assert_eq!(kept, vec!["Qwen2", "alpha beta"]);
        hotwords.personal_list = kept.into_iter().map(str::to_owned).collect();

        let alpha_org = FavoredWords::new(["alpha.org"]);
        assert_eq!(hotwords.next_personal(&alpha_org), Some(vec![]));
        hotwords.personal_list.clear();
        assert_eq!(hotwords.next_personal(&FavoredWords::new(["RMA-DM"])), None);
    }

    #[test]
    fn a_large_dictionary_clears_the_previous_boost_without_favoring_a_subset() {
        let mut hotwords = AppliedHotwords::default();
        let words = |n| FavoredWords::new((0..n).map(|i| format!("term{i}")));

        let thousand = words(1_000);
        let at_cap = hotwords.next_personal(&thousand).unwrap();
        assert_eq!(at_cap.len(), 1_000);
        hotwords.personal_list = at_cap.into_iter().map(str::to_owned).collect();

        assert_eq!(hotwords.next_personal(&words(1_001)), Some(vec![]));
        hotwords.personal_list.clear();
        assert_eq!(hotwords.next_personal(&words(1_002)), None);
        assert_eq!(hotwords.next_personal(&words(1)), Some(vec!["term0"]));
    }

    #[test]
    fn project_phrases_track_changes_filter_symbols_dedup_personal_and_respect_cap() {
        let mut hotwords = AppliedHotwords::default();
        let initial = FavoredWords::new(["Ghostty"]).with_project([
            "cargo dot toml",
            "ghostty",
            "Cargo.toml",
            "   ",
            "kokoro",
        ]);
        let kept = hotwords.next_project(&initial, &["Ghostty"]).unwrap();
        assert_eq!(kept, vec!["cargo dot toml", "kokoro"]);
        hotwords.project_list = kept.into_iter().map(str::to_owned).collect();
        assert_eq!(hotwords.next_project(&initial, &["Ghostty"]), None);

        let too_many = FavoredWords::default()
            .with_project((0..=MAX_PROJECT_PHRASES).map(|i| format!("term {i}")));
        assert_eq!(hotwords.next_project(&too_many, &[]), Some(vec![]));
        hotwords.project_list.clear();
        assert_eq!(hotwords.next_project(&too_many, &[]), None);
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
