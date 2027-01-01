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
//! ```no_run
//! use aria_stt::{tinyasr::TinyAsr, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::streaming(TinyAsr::load("model")?);
//! let persian = "fa".parse()?;
//! let mut session = Session::microphone(&transcription, &persian)?;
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
//! WAV in one call.

mod beam;
mod fbank;
mod graphs;
mod tokens;

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use aria_kit::audio::canonical_duration;
use aria_kit::backend::ModelError;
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

/// The Persian model. Nobody publishes its export, so there is nothing to
/// download. An export of another language names it in `language.txt`.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[],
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
        let language = language_of(&directory)?;
        let tokens = Tokens::load(&directory).map_err(unusable)?;
        let graphs = Graphs::load(&directory)?;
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
    speaks(&language_of(&config.model_directory)?, language)
}

fn language_of(directory: &Path) -> Result<Language, TranscriptionError> {
    let directory = validate_model_directory(directory.to_path_buf(), BACKEND, &[LANGUAGE_FILE])?;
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
    fn a_model_takes_its_own_language_in_any_region_and_no_other() {
        let own: Language = "fa".parse().unwrap();
        for asked in ["fa", "fa-IR", "auto"] {
            assert!(speaks(&own, &asked.parse().unwrap()).is_ok(), "{asked}");
        }
        for asked in ["en", "far"] {
            assert!(
                matches!(
                    speaks(&own, &asked.parse().unwrap()),
                    Err(TranscriptionError::UnsupportedLanguage { .. })
                ),
                "{asked}"
            );
        }
    }

    #[test]
    fn a_folder_names_the_one_language_its_model_writes() {
        let directory = tempfile::tempdir().unwrap();
        let named = |code: &str| {
            std::fs::write(directory.path().join(LANGUAGE_FILE), code).unwrap();
            language_of(directory.path()).ok()
        };

        assert_eq!(named("fa\n"), Some("fa".parse().unwrap()));
        assert_eq!(named("auto"), None);
        assert_eq!(named(""), None);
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
