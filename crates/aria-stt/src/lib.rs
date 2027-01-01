//! Local speech-to-text engines behind `aria-kit`'s recognition contract.
//!
//! Each engine is a module behind a Cargo feature, and none is on by default:
//! `cohere`, `moonshine`, `nemotron`, `parakeet`, `parakeet-mlx`, `whisper`,
//! `whisper-candle`, and `tinyasr`. The `microphone` feature adds live capture.
//! `EngineConfig` picks among the enabled engines at run time, on native
//! targets.

#![cfg_attr(docsrs, feature(doc_cfg))]

// Every engine config names model files on disk, which a browser lacks.
#[cfg(all(
    not(target_family = "wasm"),
    any(
        feature = "cohere",
        feature = "moonshine",
        feature = "nemotron",
        feature = "parakeet",
        all(feature = "parakeet-mlx", not(target_os = "ios")),
        feature = "whisper",
        feature = "whisper-candle",
        feature = "tinyasr"
    )
))]
mod engine;

#[cfg(all(
    any(feature = "cohere", feature = "nemotron", feature = "parakeet"),
    not(target_family = "wasm")
))]
mod execution;

pub use aria_kit::transcription::prelude;
pub use aria_kit::transcription::prelude::*;
#[cfg(all(
    not(target_family = "wasm"),
    any(
        feature = "cohere",
        feature = "moonshine",
        feature = "nemotron",
        feature = "parakeet",
        all(feature = "parakeet-mlx", not(target_os = "ios")),
        feature = "whisper",
        feature = "whisper-candle",
        feature = "tinyasr"
    )
))]
pub use engine::EngineConfig;

#[cfg(all(feature = "cohere", not(target_family = "wasm")))]
pub mod cohere;
#[cfg(all(feature = "moonshine", not(target_family = "wasm")))]
pub mod moonshine;
#[cfg(all(feature = "nemotron", not(target_family = "wasm")))]
pub mod nemotron;
#[cfg(all(feature = "parakeet", not(target_family = "wasm")))]
pub mod parakeet;
#[cfg(all(
    feature = "parakeet-mlx",
    not(target_family = "wasm"),
    not(target_os = "ios")
))]
pub mod parakeet_mlx;
#[cfg(all(
    not(target_family = "wasm"),
    any(
        feature = "parakeet",
        all(feature = "parakeet-mlx", not(target_os = "ios"))
    )
))]
mod tdt_v3;
#[cfg(all(feature = "tinyasr", not(target_family = "wasm")))]
pub mod tinyasr;
#[cfg(all(feature = "whisper", not(target_family = "wasm")))]
pub mod whisper;
#[cfg(feature = "whisper-candle")]
pub mod whisper_candle;
#[cfg(all(
    any(feature = "cohere", feature = "parakeet", feature = "tinyasr"),
    not(target_family = "wasm")
))]
mod windows;
