//! In-process recognition through the Cohere Transcribe 2 ONNX bindings.
//!
//! The model is too large to decode a growing buffer again at every step, so
//! the engine declares no stream and decodes each recording once.
//!
//! ```no_run
//! use aria_stt::{cohere::Cohere, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::complete(Cohere::load("model")?);
//! println!("{}", transcription.transcribe_file("speech.wav")?.as_str());
//! # Ok(())
//! # }
//! ```

use std::path::PathBuf;
use std::sync::Mutex;

use parakeet_rs::{CohereASR, TimedToken, TimestampMode, TranscriptMode};

use aria_kit::backend::onnx::environment;
use aria_kit::backend::{BackendError, ModelDownload, Unpack};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    Engine, Hypothesis, Language, Languages, Recognizer, SpeechModel, TimedWord,
    TranscriptionError, WindowOpening, check_cancelled, validate_model_directory,
};

use crate::execution::on_cpu;
use crate::windows;

/// Names this engine under `stt.backend` and in its own errors.
pub const NAME: &str = "cohere";

const BACKEND: &str = NAME;
const ENCODER_FILE: &str = "encoder_model_quantized.onnx";
const DECODER_FILE: &str = "decoder_model_merged_quantized.onnx";
const TOKENIZER_FILE: &str = "tokenizer.json";
const ALIGNMENT_FILE: &str = "alignment_head.onnx";
const ALIGNMENT_TOKENIZER_FILE: &str = "alignment_tokenizer.json";

/// Cohere Transcribe 2, 2.1B parameters, with 8-bit weights and the head that
/// times words. ONNX Runtime opens each `.data` file its graph names, so a
/// load doesn't require them by name.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[
        ModelDownload {
            file_name: ENCODER_FILE,
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/encoder_model_quantized.onnx",
            bytes: 7_600_703,
            sha256: "17f172ba1be8be8bb6f28a0ec892fdcd0c12703eef9fc73a7928cde8aca21150",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: "encoder_model_quantized.onnx.data",
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/encoder_model_quantized.onnx.data",
            bytes: 2_905_942_016,
            sha256: "86ce9cd8d0f5231742d51d7254aa4d9b4e33b5374fca2b02d4c52cdf23d00c84",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: DECODER_FILE,
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/decoder_model_merged_quantized.onnx",
            bytes: 756_054,
            sha256: "94c77d1c3bca56389ce1fa54ae6fc0e794cd18029f1f3e6fdcda6c5e68745bec",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: "decoder_model_merged_quantized.onnx.data",
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/decoder_model_merged_quantized.onnx.data",
            bytes: 218_206_208,
            sha256: "ec729deef273e55bc3d3876f3c8cafd2c2d56859a2860450f43655a32f434095",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: TOKENIZER_FILE,
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/tokenizer.json",
            bytes: 1_816_684,
            sha256: "e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: ALIGNMENT_FILE,
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/alignment_head.onnx",
            bytes: 73_032,
            sha256: "a7e94b47d1333e6c8627c0e55ef5ab92e42299588745bfb9111913c40acc806a",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: "alignment_head.onnx_data",
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/alignment_head.onnx_data",
            bytes: 84_966_868,
            sha256: "87431bb5af0c0f83d740f2b08d12e537616b5338044434568612506a0998ddc1",
            unpack: Unpack::Plain,
        },
        ModelDownload {
            file_name: ALIGNMENT_TOKENIZER_FILE,
            url: "https://huggingface.co/altunenes/parakeet-rs/resolve/6dc29320cd91b7f89552bd27cf2042faebc65f70/cohere-transcribe-2.0/alignment_tokenizer.json",
            bytes: 1_639_617,
            sha256: "f8cc0473d6eddf38289a2084c3a12bbf211911ff95819fe5f3ee43c113bb1587",
            unpack: Unpack::Plain,
        },
    ],
    languages: Languages {
        codes: &[
            "ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh",
        ],
        detects: true,
    },
};

pub struct Cohere {
    model: Mutex<CohereASR>,
    languages: Vec<String>,
}

#[derive(Clone)]
pub struct CohereConfig {
    pub model_directory: PathBuf,
}

impl CohereConfig {
    pub fn new(model_directory: impl Into<PathBuf>) -> Self {
        Self {
            model_directory: model_directory.into(),
        }
    }
}

impl Cohere {
    pub fn load(directory: impl Into<PathBuf>) -> Result<Self, TranscriptionError> {
        Self::load_from(CohereConfig::new(directory), &CancelToken::never())
    }
}

impl Engine for Cohere {
    const NAME: &'static str = NAME;
    const MODEL: SpeechModel = MODEL;

    type Config = CohereConfig;

    fn check_from(config: &CohereConfig) -> Result<PathBuf, TranscriptionError> {
        validate_model_directory(
            config.model_directory.clone(),
            BACKEND,
            &[
                ENCODER_FILE,
                DECODER_FILE,
                TOKENIZER_FILE,
                ALIGNMENT_FILE,
                ALIGNMENT_TOKENIZER_FILE,
            ],
        )
    }

    fn load_from(config: CohereConfig, cancel: &CancelToken) -> Result<Self, TranscriptionError> {
        check_cancelled(cancel)?;
        let directory = Self::check_from(&config)?;
        let load_error = |source: BackendError| TranscriptionError::Load {
            backend: BACKEND,
            model: directory.display().to_string(),
            source,
        };
        let environment =
            environment().map_err(|source| load_error(BackendError::engine(source)))?;
        let model =
            CohereASR::from_pretrained(&directory, Some(on_cpu().with_environment(environment)))
                .map_err(|source| load_error(BackendError::engine(source)))?;
        check_cancelled(cancel)?;
        Ok(Self {
            languages: model.supported_languages(),
            model: Mutex::new(model),
        })
    }
}

impl Recognizer for Cohere {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        check_cancelled(cancel)?;
        supported(&self.languages, language).map(drop)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        check_cancelled(cancel)?;
        let language = supported(&self.languages, language)?;
        let mut model = self
            .model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        check_cancelled(cancel)?;
        windows::recognize(samples, WindowOpening::Anywhere, |window| {
            check_cancelled(cancel)?;
            let heard = model
                .transcribe(
                    window,
                    language,
                    TranscriptMode::Verbatim,
                    Some(TimestampMode::Words),
                )
                .map_err(|source| TranscriptionError::Inference {
                    backend: BACKEND,
                    source: BackendError::engine(source),
                })?;
            check_cancelled(cancel)?;
            let words = timed_words(&heard.text, &heard.tokens);
            Ok(Hypothesis::with_words(heard.text, words))
        })
    }
}

fn supported<'a>(
    languages: &'a [String],
    language: &Language,
) -> Result<Option<&'a str>, TranscriptionError> {
    let Language::Specific(code) = language else {
        return Ok(None);
    };
    match languages.iter().find(|known| *known == code.primary()) {
        Some(known) => Ok(Some(known)),
        None => Err(TranscriptionError::UnsupportedLanguage {
            backend: BACKEND,
            language: code.as_str().to_owned(),
        }),
    }
}

fn timed_words(text: &str, tokens: &[TimedToken]) -> Vec<TimedWord> {
    let mut tokens = tokens.iter().peekable();
    let mut ended = 0.0;
    let mut words = Vec::new();
    for word in text.split_whitespace() {
        let timing = match tokens.next_if(|token| token.text == word) {
            Some(token) => TimedWord {
                start: token.start,
                end: token.end.max(token.start),
            },
            // The aligner omits punctuation-only tokens; anchor them at the prior word's end.
            None if !word.contains(char::is_alphanumeric) => TimedWord {
                start: ended,
                end: ended,
            },
            None => return Vec::new(),
        };
        ended = timing.end;
        words.push(timing);
    }
    if tokens.next().is_some() {
        return Vec::new();
    }
    words
}

#[cfg(test)]
mod tests {
    use aria_kit::backend::ModelError;

    use super::*;

    fn token(text: &str, start: f32, end: f32) -> TimedToken {
        TimedToken {
            text: text.to_owned(),
            start,
            end,
        }
    }

    fn languages() -> Vec<String> {
        ["de", "en"].map(str::to_owned).to_vec()
    }

    #[test]
    #[ignore = "requires ARIA_TEST_COHERE_MODEL"]
    fn the_shipped_model_reports_the_languages_listed_for_it() {
        let directory =
            std::env::var("ARIA_TEST_COHERE_MODEL").expect("set ARIA_TEST_COHERE_MODEL");
        let model = Cohere::load(directory).unwrap();

        let mut reported: Vec<_> = model.languages.iter().map(AsRef::<str>::as_ref).collect();
        reported.sort_unstable();
        assert_eq!(reported, MODEL.languages.codes);
    }

    #[test]
    fn a_word_of_punctuation_sits_where_the_word_before_it_ended() {
        let words = timed_words(
            "Wait - now.",
            &[token("Wait", 0.2, 0.5), token("now.", 0.9, 1.2)],
        );

        let spans: Vec<_> = words.iter().map(|word| (word.start, word.end)).collect();
        assert_eq!(spans, [(0.2, 0.5), (0.5, 0.5), (0.9, 1.2)]);
    }

    #[test]
    fn times_that_do_not_follow_the_text_are_dropped() {
        assert!(timed_words("one two", &[token("one", 0.0, 0.1)]).is_empty());
        assert!(timed_words("one", &[token("one", 0.0, 0.1), token("two", 0.2, 0.3)]).is_empty());
        assert!(timed_words("今日は", &[token("今", 0.0, 0.1), token("日", 0.1, 0.2)]).is_empty());
    }

    #[test]
    fn a_regional_language_uses_its_primary_code_and_an_unknown_one_is_refused() {
        let languages = languages();
        let read = |code: &str| {
            supported(&languages, &code.parse().unwrap()).map(|c| c.map(str::to_owned))
        };

        assert_eq!(read("en-us").unwrap().as_deref(), Some("en"));
        assert_eq!(read("auto").unwrap(), None);
        assert!(matches!(
            read("sv"),
            Err(TranscriptionError::UnsupportedLanguage { language, .. }) if language == "sv"
        ));
    }

    #[test]
    fn a_model_without_word_times_names_the_missing_file() {
        let directory = tempfile::tempdir().expect("tempdir");
        for file in [ENCODER_FILE, DECODER_FILE, TOKENIZER_FILE] {
            std::fs::write(directory.path().join(file), b"x").expect("written");
        }

        let outcome = Cohere::check_from(&CohereConfig::new(directory.path()));

        assert!(matches!(
            outcome,
            Err(TranscriptionError::Model {
                source: ModelError::Missing {
                    file: "alignment_head.onnx",
                    ..
                },
                ..
            })
        ));
    }
}
