//! Voice embeddings through the WeSpeaker ONNX graph.
//!
//! One window of 16 kHz audio in, one unit-norm vector out; two vectors of
//! the same voice point the same way, so a cosine says whether two stretches
//! of speech came from one person. Grouping those vectors into speakers is
//! the caller's policy, not this crate's.
//!
//! ```no_run
//! use aria_speaker::wespeaker::WeSpeaker;
//! use aria_kit::speaker::Embedder;
//!
//! # fn main() -> Result<(), aria_kit::speaker::SpeakerError> {
//! let mut engine = WeSpeaker::load(std::path::Path::new("model.onnx"))?;
//! let embedding = engine.embed(&vec![0.0; 16_000])?;
//! # Ok(())
//! # }
//! ```

mod fbank;

use std::path::{Path, PathBuf};

use aria_kit::backend::onnx::session_builder;
use aria_kit::backend::{BackendError, ModelDownload, Unpack};
use aria_kit::speaker::{Embedder, Engine, SpeakerError, normalized, validate_model_file};
use ort::session::Session;
use ort::value::Tensor;

use fbank::fbank;

pub const NAME: &str = "wespeaker";

/// ResNet34-LM, trained on VoxCeleb.
pub const MODEL: &[ModelDownload] = &[ModelDownload {
    file_name: "model.onnx",
    url: "https://huggingface.co/Wespeaker/wespeaker-voxceleb-resnet34-LM/resolve/f0c48c298fd835726c27956a5d617bad7115627e/voxceleb_resnet34_LM.onnx",
    bytes: 26_530_309,
    sha256: "7bb2f06e9df17cdf1ef14ee8a15ab08ed28e8d0ef5054ee135741560df2ec068",
    unpack: Unpack::Plain,
}];

/// The width of every embedding this model produces, and so of every
/// enrolled profile that can be compared against one.
pub const EMBEDDING_DIM: usize = 256;

// Under the 500 ms check window so brief consonant closures keep the first check.
const MIN_WINDOW_SAMPLES: usize = 6_400;
const NOISE_FLOOR_RMS: f32 = 0.0002;
const RELATIVE_SPEECH_RATIO: f32 = 0.02;
const FEATURES_INPUT: &str = "feats";
const EMBEDDING_OUTPUT: &str = "embs";

pub struct Config {
    pub model: PathBuf,
}

/// A loaded WeSpeaker graph. Holding one is proof the model runs: loading
/// scores a dummy window before returning.
pub struct WeSpeaker {
    session: Session,
}

impl WeSpeaker {
    pub fn load(model: &Path) -> Result<Self, SpeakerError> {
        Self::load_from(Config {
            model: model.to_path_buf(),
        })
    }
}

impl Engine for WeSpeaker {
    const NAME: &'static str = NAME;
    const MODEL: &'static [ModelDownload] = MODEL;

    type Config = Config;

    fn check_from(config: &Self::Config) -> Result<PathBuf, SpeakerError> {
        validate_model_file(config.model.clone(), NAME)
    }

    fn load_from(config: Self::Config) -> Result<Self, SpeakerError> {
        let model = Self::check_from(&config)?;
        let mut session = session_builder()
            .and_then(|mut builder| builder.commit_from_file(&model))
            .map_err(|source| SpeakerError::Load {
                backend: NAME,
                model: model.display().to_string(),
                source: BackendError::engine(source),
            })?;
        infer(&mut session, &[[0.0; fbank::N_MELS]; 100])?;
        Ok(Self { session })
    }
}

impl Embedder for WeSpeaker {
    /// Silent stretches are cut before the features are taken. A pause inside
    /// the window would otherwise skew the per-bin mean subtraction.
    fn embed(&mut self, window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
        let Some(voiced) = voiced_samples(window) else {
            return Ok(None);
        };
        let features = fbank(&voiced);
        if features.is_empty() {
            return Ok(None);
        }
        Ok(normalized(infer(&mut self.session, &features)?))
    }

    fn dimension(&self) -> usize {
        EMBEDDING_DIM
    }
}

fn voiced_samples(window: &[f32]) -> Option<Vec<f32>> {
    let chunks: Vec<(&[f32], f32)> = window
        .chunks(fbank::FRAME_LENGTH)
        .filter_map(|chunk| {
            let power = chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32;
            let rms = power.sqrt();
            rms.is_finite().then_some((chunk, rms))
        })
        .collect();
    if chunks.is_empty() {
        return None;
    }
    let mut levels: Vec<f32> = chunks.iter().map(|&(_, rms)| rms).collect();
    levels.sort_by(f32::total_cmp);
    // 90th percentile avoids letting a single click set the threshold.
    let active = levels[((levels.len() - 1) * 9) / 10];
    if active < NOISE_FLOOR_RMS {
        return None;
    }
    let threshold = (active * RELATIVE_SPEECH_RATIO).max(NOISE_FLOOR_RMS);
    let voiced: Vec<f32> = chunks
        .into_iter()
        .filter(|&(_, rms)| rms >= threshold)
        .flat_map(|(chunk, _)| chunk.iter().copied())
        .collect();
    (voiced.len() >= MIN_WINDOW_SAMPLES).then_some(voiced)
}

fn infer(
    session: &mut Session,
    features: &[[f32; fbank::N_MELS]],
) -> Result<Vec<f32>, SpeakerError> {
    let inference = |source| SpeakerError::Inference {
        backend: NAME,
        source,
    };
    let flat: Vec<f32> = features.iter().flatten().copied().collect();
    let shape = [1, features.len() as i64, fbank::N_MELS as i64];
    let input = Tensor::from_array((shape, flat))
        .map_err(|error| inference(BackendError::engine(error)))?;
    let mut outputs = session
        .run(ort::inputs![FEATURES_INPUT => input])
        .map_err(|error| inference(BackendError::engine(error)))?;
    let value = outputs.remove(EMBEDDING_OUTPUT).ok_or_else(|| {
        inference(BackendError::Unusable(format!(
            "the model returned no {EMBEDDING_OUTPUT} output"
        )))
    })?;
    let (_shape, values) = value
        .try_extract_tensor::<f32>()
        .map_err(|error| inference(BackendError::engine(error)))?;
    if values.len() != EMBEDDING_DIM {
        return Err(inference(BackendError::Unusable(format!(
            "the model returned {} values, expected {EMBEDDING_DIM}",
            values.len()
        ))));
    }
    Ok(values.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voiced_samples_adapts_to_level_and_strips_pauses() {
        assert!(voiced_samples(&vec![0.001; 8_000]).is_some());
        assert!(voiced_samples(&vec![0.0001; 8_000]).is_none());

        let mut paused = vec![0.2; 8_000];
        paused.extend(vec![0.003; 4_000]);
        assert_eq!(voiced_samples(&paused).unwrap().len(), 8_000);

        let mut closures = vec![0.05; 8_000];
        closures[1_600..2_000].fill(0.0);
        closures[5_200..5_600].fill(0.0);
        assert_eq!(voiced_samples(&closures).unwrap().len(), 7_200);
    }

    #[test]
    fn non_finite_frames_are_ignored_and_cannot_collapse_threshold() {
        let mut audio = vec![0.1; 8_000];
        audio.extend(vec![0.0005; 4_000]);
        audio.extend(vec![f32::NAN; 2_000]);
        audio.extend(vec![f32::INFINITY; 2_000]);

        let voiced = voiced_samples(&audio).expect("finite speech frames still embed");
        assert_eq!(voiced.len(), 8_000);
        assert!(voiced.iter().all(|s| s.is_finite()));
        assert!(voiced_samples(&vec![f32::NAN; 8_000]).is_none());
        assert!(voiced_samples(&vec![f32::INFINITY; 8_000]).is_none());
    }
}
