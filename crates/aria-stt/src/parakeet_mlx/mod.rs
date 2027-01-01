//! Transcription through a supervised parakeet-mlx child process.
//!
//! The model runs as an MLX child process on macOS. Recordings reach it as
//! 16-bit PCM over its pipe, never as files.
//!
//! ```no_run
//! use aria_stt::{parakeet_mlx::ParakeetMlx, prelude::*};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let transcription = Transcription::complete(ParakeetMlx::load("interpreter", "model")?)
//!     .with(RemoveHesitations)
//!     .with(VocabularyMatcher::new(["aria-stt", "Cargo.toml"])?);
//! let mut recording = RecordingReader::from_wav_file("recording.wav")?;
//! let transcript: Transcript = transcription.transcribe(&mut recording, &Language::ENGLISH)?;
//! # Ok(())
//! # }
//! ```
//!
//! The engine decodes one finished recording per request. With
//! [`ParakeetMlx::stream_chunks`] the sidecar feeds that recording through
//! the model's native streaming path in capture-sized chunks, reproducing
//! what a live microphone at that cadence would have produced.

mod engine;
mod protocol;

use aria_kit::transcription::SpeechModel;

pub use engine::{ParakeetMlx, ParakeetMlxConfig};

/// Names this engine under `stt.backend` and in its own errors.
pub const NAME: &str = "parakeet-mlx";

/// Parakeet TDT 0.6B v3. The sidecar fetches it into its own cache.
pub const MODEL: SpeechModel = SpeechModel {
    files: &[],
    languages: crate::tdt_v3::LANGUAGES,
};
