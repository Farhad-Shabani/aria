use std::path::Path;
use std::time::Duration;

use aria_kit::audio::{ResampleError, WavError, read_wav};

pub(super) fn samples(wav: &Path, longest: Duration) -> Result<Vec<f32>, AudioError> {
    let clip = read_wav(wav)?;
    if clip.duration() > longest {
        return Err(WavError::TooLong {
            path: wav.to_path_buf(),
            maximum_duration: longest,
        }
        .into());
    }
    Ok(clip.into_canonical()?.into_samples())
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error(transparent)]
    Wav(#[from] WavError),
    #[error(transparent)]
    Resample(#[from] ResampleError),
}
