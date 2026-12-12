use std::path::Path;
use std::time::Duration;

use aria_kit::audio::{CaptureError, WavError, WavReplayCapture, canonical_wav_duration};

pub const LONGEST_ENTRY: Duration = aria_settings::config::DEFAULT_RECORDING_TIMEOUT;

/// This checks the WAV header and permissions without decoding samples.
pub fn check_entry(audio: &Path) -> Result<(), CaptureError> {
    WavReplayCapture::check(audio, LONGEST_ENTRY)?;
    if canonical_wav_duration(audio)? > LONGEST_ENTRY {
        return Err(WavError::TooLong {
            path: audio.to_path_buf(),
            maximum_duration: LONGEST_ENTRY,
        }
        .into());
    }
    Ok(())
}
