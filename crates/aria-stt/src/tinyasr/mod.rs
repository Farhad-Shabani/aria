//! In-process recognition through TinyASR's Zapformer transducers, exported to
//! ONNX graphs.
//!
//! An export holds `encoder.onnx`, `decoder.onnx`, `joiner.onnx`, `tokens.txt`,
//! and `language.txt`. It transcribes one language, whose code is all that
//! `language.txt` holds. The encoder reads a whole window at once, so it
//! streams by agreement. The decoder's input shape fixes how many tokens it
//! reads. The joiner returns `logits`, and `durations`: scores for how many
//! encoder frames each token lasts, from zero up.
//!
//! With the `tinyasr` and `microphone` features, speak Persian and pause.
//! Each finalized segment prints on its own line, followed by the full transcript.
//!
//! ```no_run
//! use aria_stt::{tinyasr::TinyAsr, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::streaming(TinyAsr::load("model")?);
//! let persian = "fa".parse()?;
//! let mut microphone = Microphone::open()?;
//! let (recording, _stopper) = microphone.record(RecordingMode::StopOnSilence {
//!     trailing_silence: Default::default(),
//!     hears_whispers: true,
//! })?;
//! let mut session = Session::over(&transcription, &persian, recording)?;
//!
//! while let Some(segment) = session.next_finalized()? {
//!     println!("{}", segment.as_str());
//! }
//! println!("Complete: {}", session.finish()?.as_str());
//! # Ok(())
//! # }
//! ```
//!
//! For audio you already hold, [`crate::Transcription::transcribe_file`] decodes a
//! WAV in one call.

mod beam;
mod fbank;
mod graphs;
mod tokens;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use aria_kit::audio::canonical_duration;
use aria_kit::backend::{ModelDownload, ModelError, Unpack};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    Cadence, Engine, Hypothesis, Language, Languages, Recognizer, SpeechModel, Stream,
    StreamingEngine, TranscriptionError, WindowOpening, check_cancelled, validate_model_directory,
};

use crate::windows;
use graphs::Graphs;
use tokens::Tokens;

/// Names this engine under `stt.backend` and in its own errors.
pub const NAME: &str = "tinyasr";

const BACKEND: &str = NAME;

const LANGUAGE_FILE: &str = "language.txt";

/// The Persian model. An export of another language names it in `language.txt`.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[
        ModelDownload {
            file_name: graphs::ENCODER_FILE,
            url: "https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8/resolve/40301f4fc5494ae2deeb10c3dc241b6fbc1eab8d/encoder.onnx",
            bytes: 66_620_524,
            sha256: "65af764aeaf0cba93ec3ff0e9de7c8aeba494a8842dc4e25798f5fa42ad36621",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: graphs::DECODER_FILE,
            url: "https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8/resolve/40301f4fc5494ae2deeb10c3dc241b6fbc1eab8d/decoder.onnx",
            bytes: 1_243_878,
            sha256: "dafd1553eebc6e1c02fd07ec68a561ecb2140910cdf83a1db9ce7c1c90ef93c8",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: graphs::JOINER_FILE,
            url: "https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8/resolve/40301f4fc5494ae2deeb10c3dc241b6fbc1eab8d/joiner.onnx",
            bytes: 549_123,
            sha256: "5e5b06037db2c1140d98ad208c29c88d49b368e8546319723752b8bc573e00a6",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: tokens::TOKENS_FILE,
            url: "https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8/resolve/40301f4fc5494ae2deeb10c3dc241b6fbc1eab8d/tokens.txt",
            bytes: 12_353,
            sha256: "c6a79d3792392b1f3613d92576dcb76a972274638fcb7cc0b61baccf26798e3d",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: LANGUAGE_FILE,
            url: "https://huggingface.co/FarhadShabani/tinyasr-fa-onnx-int8/resolve/40301f4fc5494ae2deeb10c3dc241b6fbc1eab8d/language.txt",
            bytes: 3,
            sha256: "83170d1119c054cefcd3d2f2192b2e6e93b0a7664b934ef559ab11ceae5b482b",
            unpack: Unpack::Plain,
        },
    ],
    languages: Languages {
        codes: &["fa"],
        detects: false,
    },
};

/// Matches Parakeet's stride and buffer. A decode of the full buffer took
/// 280 ms at best on a busy M4 Max, just over half the stride. On 179
/// development clips, 6.7% of words were wrong without the unsettled tail and
/// 6.3% with it. A longer one helped no further.
pub const CADENCE: Cadence = Cadence::from_millis(500, 20_000).with_unsettled_tail(600);

/// Matches Parakeet's. Opening anywhere instead made no difference: 6.3% of
/// words were wrong either way on 179 development clips.
const OPENING: WindowOpening = WindowOpening::OnLeadIn {
    first_word_tolerance: Duration::from_millis(200),
};

pub struct TinyAsr {
    graphs: Mutex<Graphs>,
    tokens: Tokens,
    language: Language,
}

#[derive(Clone)]
pub struct TinyAsrConfig {
    pub model_directory: PathBuf,
}

impl TinyAsrConfig {
    pub fn new(model_directory: impl Into<PathBuf>) -> Self {
        Self {
            model_directory: model_directory.into(),
        }
    }
}

impl TinyAsr {
    pub fn load(directory: impl Into<PathBuf>) -> Result<Self, TranscriptionError> {
        Self::load_from(TinyAsrConfig::new(directory), &CancelToken::never())
    }
}

impl Engine for TinyAsr {
    const NAME: &'static str = NAME;
    const MODEL: SpeechModel = MODEL;

    type Config = TinyAsrConfig;

    fn check_from(config: &TinyAsrConfig) -> Result<PathBuf, TranscriptionError> {
        validate_model_directory(
            config.model_directory.clone(),
            BACKEND,
            &[
                graphs::ENCODER_FILE,
                graphs::DECODER_FILE,
                graphs::JOINER_FILE,
                tokens::TOKENS_FILE,
                LANGUAGE_FILE,
            ],
        )
    }

    fn load_from(config: TinyAsrConfig, cancel: &CancelToken) -> Result<Self, TranscriptionError> {
        check_cancelled(cancel)?;
        let directory = Self::check_from(&config)?;
        check_cancelled(cancel)?;
        let language = read_language(&directory)?;
        check_cancelled(cancel)?;
        let tokens = Tokens::load(&directory).map_err(unusable)?;
        let graphs = Graphs::load(&directory, cancel)?;
        if graphs
            .outputs()
            .is_some_and(|outputs| outputs != tokens.ids().len())
        {
            return Err(graphs::malformed(
                directory.join(tokens::TOKENS_FILE),
                "the joiner scores another number of tokens",
            ));
        }
        check_cancelled(cancel)?;
        Ok(Self {
            graphs: Mutex::new(graphs),
            tokens,
            language,
        })
    }
}

impl StreamingEngine for TinyAsr {
    const STREAM: Stream = Stream::Agreement {
        cadence: CADENCE,
        opening: OPENING,
        decodes_any_length: true,
    };
}

impl Recognizer for TinyAsr {
    fn validate_language(
        &self,
        language: &Language,
        _cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        speaks(&self.language, language)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        speaks(&self.language, language)?;
        let mut graphs = self
            .graphs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        check_cancelled(cancel)?;
        windows::recognize(samples, OPENING, |window| {
            let written = graphs.recognize(window, self.tokens.ids(), cancel)?;
            Ok(self.tokens.read(
                &written,
                canonical_duration(window.len() as u64).as_secs_f32(),
            ))
        })
    }
}

/// Refuses a language the configured model doesn't write, without loading it.
pub(crate) fn check_language(
    config: &TinyAsrConfig,
    language: &Language,
) -> Result<(), TranscriptionError> {
    let directory =
        validate_model_directory(config.model_directory.clone(), BACKEND, &[LANGUAGE_FILE])?;
    speaks(&read_language(&directory)?, language)
}

fn read_language(directory: &Path) -> Result<Language, TranscriptionError> {
    let path = directory.join(LANGUAGE_FILE);
    let code = std::fs::read_to_string(&path).map_err(|source| {
        unusable(ModelError::Unreadable {
            path: path.clone(),
            source,
        })
    })?;
    match code.trim().parse() {
        Ok(language @ Language::Specific(_)) => Ok(language),
        Ok(Language::Automatic) => Err(graphs::malformed(path, "expected one language code")),
        Err(error) => Err(graphs::malformed(path, error)),
    }
}

fn unusable(source: ModelError) -> TranscriptionError {
    TranscriptionError::Model {
        backend: BACKEND,
        source,
    }
}

/// Accepts the model's language in any region, and automatic, which hears all
/// speech as that language.
fn speaks(own: &Language, asked: &Language) -> Result<(), TranscriptionError> {
    if *asked == Language::Automatic || own.same_language(asked) {
        return Ok(());
    }
    Err(TranscriptionError::UnsupportedLanguage {
        backend: BACKEND,
        language: asked.as_str().to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_names_the_one_language_its_model_writes() {
        let directory = tempfile::tempdir().unwrap();
        let config = crate::EngineConfig::TinyAsr(TinyAsrConfig::new(directory.path()));
        let check = |code: &str, asked: &str| {
            std::fs::write(directory.path().join(LANGUAGE_FILE), code).unwrap();
            config.check_language(&asked.parse().unwrap())
        };

        check("fa\n", "fa-IR").unwrap();
        assert!(matches!(
            check("fa", "far"),
            Err(TranscriptionError::UnsupportedLanguage { .. })
        ));
        for invalid in ["auto", ""] {
            assert!(matches!(
                check(invalid, "fa"),
                Err(TranscriptionError::Model { .. })
            ));
        }
    }

    fn empty_export() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        for file in MODEL.files {
            std::fs::write(directory.path().join(file.file_name), []).unwrap();
        }
        directory
    }

    #[test]
    fn resolving_files_leaves_malformed_language_metadata_for_load() {
        let directory = empty_export();
        let config = TinyAsrConfig::new(directory.path());
        TinyAsr::check_from(&config).unwrap();
        assert!(matches!(
            TinyAsr::load_from(config, &CancelToken::never()),
            Err(TranscriptionError::Model {
                source: ModelError::Malformed { path, .. },
                ..
            }) if path.ends_with(LANGUAGE_FILE)
        ));
    }

    #[test]
    fn cancellation_during_model_validation_preempts_malformed_metadata() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let directory = empty_export();
        let started = AtomicBool::new(false);
        let cancel = CancelToken::from_fn(move || started.swap(true, Ordering::Relaxed));
        assert!(matches!(
            TinyAsr::load_from(TinyAsrConfig::new(directory.path()), &cancel),
            Err(TranscriptionError::Cancelled)
        ));
    }

    #[test]
    fn a_cancelled_load_stops_before_model_validation() {
        let cancel = CancelToken::new();
        cancel.cancel();

        assert!(matches!(
            TinyAsr::load_from(TinyAsrConfig::new("/missing"), &cancel),
            Err(TranscriptionError::Cancelled)
        ));
    }
}
