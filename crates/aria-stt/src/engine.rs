//! Runtime choice among this crate's engines.

use std::path::PathBuf;

use aria_kit::cancel::CancelToken;
#[cfg(any(
    feature = "moonshine",
    feature = "nemotron",
    feature = "parakeet",
    feature = "whisper",
    feature = "tinyasr"
))]
use aria_kit::transcription::StreamingEngine;
#[cfg(any(feature = "moonshine", feature = "nemotron"))]
use aria_kit::transcription::english_only;
use aria_kit::transcription::{Engine, Language, Recognizer, Stream, TranscriptionError};

/// One engine's configuration, for a caller that picks the engine at run time.
///
/// A variant exists only while its engine's feature is on. Another crate in
/// the build can turn on more features, so a match needs a wildcard arm.
///
/// ```
/// use aria_kit::transcription::{Transcription, Recognizer, Streaming};
/// use aria_stt::{CancelToken, EngineConfig, TranscriptionError};
///
/// fn live(
///     config: EngineConfig,
/// ) -> Result<Option<Transcription<Box<dyn Recognizer>, Streaming>>, TranscriptionError> {
///     let Some(stream) = config.stream() else {
///         return Ok(None);
///     };
///     config.check()?;
///     let recognizer = config.load(&CancelToken::never())?;
///     Ok(Some(Transcription::stream(stream, recognizer)))
/// }
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub enum EngineConfig {
    #[cfg(feature = "cohere")]
    Cohere(crate::cohere::CohereConfig),
    #[cfg(feature = "moonshine")]
    Moonshine(crate::moonshine::MoonshineConfig),
    #[cfg(feature = "nemotron")]
    Nemotron(crate::nemotron::NemotronConfig),
    #[cfg(feature = "parakeet")]
    Parakeet(crate::parakeet::ParakeetConfig),
    #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
    ParakeetMlx(crate::parakeet_mlx::ParakeetMlxConfig),
    #[cfg(feature = "whisper")]
    Whisper(crate::whisper::WhisperConfig),
    #[cfg(feature = "whisper-candle")]
    WhisperCandle(crate::whisper_candle::WhisperCandleConfig),
    #[cfg(feature = "tinyasr")]
    TinyAsr(crate::tinyasr::TinyAsrConfig),
}

impl EngineConfig {
    pub fn name(&self) -> &'static str {
        match self {
            #[cfg(feature = "cohere")]
            Self::Cohere(_) => crate::cohere::NAME,
            #[cfg(feature = "moonshine")]
            Self::Moonshine(_) => crate::moonshine::NAME,
            #[cfg(feature = "nemotron")]
            Self::Nemotron(_) => crate::nemotron::NAME,
            #[cfg(feature = "parakeet")]
            Self::Parakeet(_) => crate::parakeet::NAME,
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            Self::ParakeetMlx(_) => crate::parakeet_mlx::NAME,
            #[cfg(feature = "whisper")]
            Self::Whisper(_) => crate::whisper::NAME,
            #[cfg(feature = "whisper-candle")]
            Self::WhisperCandle(_) => crate::whisper_candle::NAME,
            #[cfg(feature = "tinyasr")]
            Self::TinyAsr(_) => crate::tinyasr::NAME,
        }
    }

    /// The engine's [`StreamingEngine::STREAM`], or `None` for an engine that
    /// is not a [`StreamingEngine`].
    pub fn stream(&self) -> Option<Stream> {
        match self {
            #[cfg(feature = "cohere")]
            Self::Cohere(_) => None,
            #[cfg(feature = "moonshine")]
            Self::Moonshine(_) => Some(crate::moonshine::Moonshine::STREAM),
            #[cfg(feature = "nemotron")]
            Self::Nemotron(_) => Some(crate::nemotron::Nemotron::STREAM),
            #[cfg(feature = "parakeet")]
            Self::Parakeet(_) => Some(crate::parakeet::Parakeet::STREAM),
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            Self::ParakeetMlx(_) => None,
            #[cfg(feature = "whisper")]
            Self::Whisper(_) => Some(crate::whisper::Whisper::STREAM),
            #[cfg(feature = "whisper-candle")]
            Self::WhisperCandle(_) => None,
            #[cfg(feature = "tinyasr")]
            Self::TinyAsr(_) => Some(crate::tinyasr::TinyAsr::STREAM),
        }
    }

    /// Resolves what [`load`](Self::load) would read, without reading it or
    /// starting a child.
    pub fn check(&self) -> Result<PathBuf, TranscriptionError> {
        match self {
            #[cfg(feature = "cohere")]
            Self::Cohere(config) => crate::cohere::Cohere::check_from(config),
            #[cfg(feature = "moonshine")]
            Self::Moonshine(config) => crate::moonshine::Moonshine::check_from(config),
            #[cfg(feature = "nemotron")]
            Self::Nemotron(config) => crate::nemotron::Nemotron::check_from(config),
            #[cfg(feature = "parakeet")]
            Self::Parakeet(config) => crate::parakeet::Parakeet::check_from(config),
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            Self::ParakeetMlx(config) => crate::parakeet_mlx::ParakeetMlx::check_from(config),
            #[cfg(feature = "whisper")]
            Self::Whisper(config) => crate::whisper::Whisper::check_from(config),
            #[cfg(feature = "whisper-candle")]
            Self::WhisperCandle(config) => crate::whisper_candle::WhisperCandle::check_from(config),
            #[cfg(feature = "tinyasr")]
            Self::TinyAsr(config) => crate::tinyasr::TinyAsr::check_from(config),
        }
    }

    /// Refuses a language that the engine or its model folder already rules
    /// out. The other engines know their languages only once they load.
    pub fn check_language(&self, language: &Language) -> Result<(), TranscriptionError> {
        let _ = language;
        match self {
            #[cfg(feature = "cohere")]
            Self::Cohere(_) => Ok(()),
            #[cfg(feature = "moonshine")]
            Self::Moonshine(_) => english_only(crate::moonshine::NAME, language),
            #[cfg(feature = "nemotron")]
            Self::Nemotron(_) => english_only(crate::nemotron::NAME, language),
            #[cfg(feature = "parakeet")]
            Self::Parakeet(_) => Ok(()),
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            Self::ParakeetMlx(_) => Ok(()),
            #[cfg(feature = "whisper")]
            Self::Whisper(_) => Ok(()),
            #[cfg(feature = "whisper-candle")]
            Self::WhisperCandle(_) => Ok(()),
            #[cfg(feature = "tinyasr")]
            Self::TinyAsr(config) => crate::tinyasr::check_language(config, language),
        }
    }

    pub fn load(self, cancel: &CancelToken) -> Result<Box<dyn Recognizer>, TranscriptionError> {
        fn boxed(engine: impl Recognizer + 'static) -> Box<dyn Recognizer> {
            Box::new(engine)
        }

        match self {
            #[cfg(feature = "cohere")]
            Self::Cohere(config) => crate::cohere::Cohere::load_from(config, cancel).map(boxed),
            #[cfg(feature = "moonshine")]
            Self::Moonshine(config) => {
                crate::moonshine::Moonshine::load_from(config, cancel).map(boxed)
            }
            #[cfg(feature = "nemotron")]
            Self::Nemotron(config) => {
                crate::nemotron::Nemotron::load_from(config, cancel).map(boxed)
            }
            #[cfg(feature = "parakeet")]
            Self::Parakeet(config) => {
                crate::parakeet::Parakeet::load_from(config, cancel).map(boxed)
            }
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            Self::ParakeetMlx(config) => {
                crate::parakeet_mlx::ParakeetMlx::load_from(config, cancel).map(boxed)
            }
            #[cfg(feature = "whisper")]
            Self::Whisper(config) => crate::whisper::Whisper::load_from(config, cancel).map(boxed),
            #[cfg(feature = "whisper-candle")]
            Self::WhisperCandle(config) => {
                crate::whisper_candle::WhisperCandle::load_from(config, cancel).map(boxed)
            }
            #[cfg(feature = "tinyasr")]
            Self::TinyAsr(config) => crate::tinyasr::TinyAsr::load_from(config, cancel).map(boxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn configs(missing: &Path) -> Vec<EngineConfig> {
        vec![
            #[cfg(feature = "cohere")]
            EngineConfig::Cohere(crate::cohere::CohereConfig::new(missing)),
            #[cfg(feature = "moonshine")]
            EngineConfig::Moonshine(crate::moonshine::MoonshineConfig::new(missing)),
            #[cfg(feature = "nemotron")]
            EngineConfig::Nemotron(crate::nemotron::NemotronConfig::new(missing)),
            #[cfg(feature = "parakeet")]
            EngineConfig::Parakeet(crate::parakeet::ParakeetConfig::new(
                missing,
                crate::parakeet::Device::Cpu,
            )),
            #[cfg(all(feature = "parakeet-mlx", not(target_os = "ios")))]
            EngineConfig::ParakeetMlx(crate::parakeet_mlx::ParakeetMlxConfig {
                interpreter: missing.to_path_buf(),
                model: "unused".to_owned(),
            }),
            #[cfg(feature = "whisper")]
            EngineConfig::Whisper(crate::whisper::WhisperConfig::new(missing)),
            #[cfg(feature = "whisper-candle")]
            EngineConfig::WhisperCandle(crate::whisper_candle::WhisperCandleConfig::new(missing)),
            #[cfg(feature = "tinyasr")]
            EngineConfig::TinyAsr(crate::tinyasr::TinyAsrConfig::new(missing)),
        ]
    }

    fn names_engine(error: &TranscriptionError, name: &str) -> bool {
        matches!(
            error,
            TranscriptionError::Model { backend, .. } | TranscriptionError::Load { backend, .. }
                if *backend == name
        )
    }

    #[cfg(all(feature = "moonshine", feature = "nemotron", feature = "tinyasr"))]
    #[test]
    fn a_model_of_one_language_refuses_others_before_it_loads() {
        let directory = tempfile::tempdir().expect("test directory should be created");
        std::fs::write(directory.path().join("language.txt"), "fa").unwrap();

        for config in configs(directory.path()) {
            let takes = |language: &str| config.check_language(&language.parse().unwrap()).is_ok();
            let expected = match config.name() {
                crate::moonshine::NAME | crate::nemotron::NAME => [false, true, true],
                crate::tinyasr::NAME => [true, false, true],
                _ => [true; 3],
            };

            assert_eq!(
                ["fa", "en", "auto"].map(takes),
                expected,
                "{}",
                config.name()
            );
        }
    }

    #[test]
    fn each_config_checks_and_loads_through_its_own_engine() {
        let directory = tempfile::tempdir().expect("test directory should be created");
        let missing = directory.path().join("missing");

        for config in configs(&missing) {
            let name = config.name();
            let checked = config.check().expect_err("a missing model fails its check");
            let Err(loaded) = config.load(&CancelToken::never()) else {
                panic!("{name} loaded a missing model");
            };

            assert!(names_engine(&checked, name), "{name} check: {checked}");
            assert!(names_engine(&loaded, name), "{name} load: {loaded}");
        }
    }
}
