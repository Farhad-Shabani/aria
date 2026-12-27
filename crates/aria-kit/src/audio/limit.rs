//! The most audio capture may keep in one recording, and the writer that
//! holds it to that length.

use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "microphone")]
use super::MAX_RECORDING_SAMPLES;
use super::recording::{Halt, Recording, RecordingWriter};
use super::{CANONICAL_SAMPLE_RATE, MAX_RECORDING_DURATION, canonical_samples};

const MIN_RECORDING_DURATION: Duration =
    Duration::from_nanos(1_000_000_000 / CANONICAL_SAMPLE_RATE as u64);

type Result<T> = std::result::Result<T, LengthError>;

/// Appends capture's 16-bit samples to its [`Recording`], refusing any that
/// would take it past its maximum length.
pub(super) struct LimitedWriter {
    recording: Arc<Recording>,
    samples_written: u64,
    maximum_samples: u64,
}

impl LimitedWriter {
    pub(super) fn new(maximum_duration: Duration, writer: &RecordingWriter) -> Result<Self> {
        Ok(Self {
            recording: writer.recording(),
            samples_written: 0,
            maximum_samples: maximum_samples(maximum_duration)?,
        })
    }

    #[cfg(feature = "microphone")]
    pub(super) fn with_extra_samples(
        maximum_duration: Duration,
        extra_samples: usize,
        writer: &RecordingWriter,
    ) -> Result<Self> {
        let limit = maximum_samples(maximum_duration)?;
        let maximum_samples = limit
            .saturating_add(extra_samples as u64)
            .min(MAX_RECORDING_SAMPLES);
        Ok(Self {
            recording: writer.recording(),
            samples_written: 0,
            maximum_samples,
        })
    }

    #[cfg(feature = "microphone")]
    pub(super) fn maximum_samples(&self) -> u64 {
        self.maximum_samples
    }

    pub(super) fn push(&mut self, samples: &[i16]) -> Result<()> {
        self.samples_written = self.checked(samples)?;
        self.recording.append(samples);
        Ok(())
    }

    /// [`Self::push`], once every reader has caught up: see
    /// [`Recording::append_when_caught_up`].
    pub(super) fn push_when_caught_up(
        &mut self,
        samples: &[i16],
        stopped: &dyn Fn() -> bool,
        stall: Duration,
    ) -> Result<std::result::Result<(), Halt>> {
        let written = self.checked(samples)?;
        let pushed = self
            .recording
            .append_when_caught_up(samples, stopped, stall);
        if pushed.is_ok() {
            self.samples_written = written;
        }
        Ok(pushed)
    }

    /// How many samples the recording holds once `samples` are written, if
    /// that stays within its limit.
    fn checked(&self, samples: &[i16]) -> Result<u64> {
        let attempted_samples = self.samples_written + samples.len() as u64;
        if attempted_samples > self.maximum_samples {
            return Err(LengthError::LimitExceeded {
                attempted_samples,
                maximum_samples: self.maximum_samples,
            });
        }
        Ok(attempted_samples)
    }

    /// Refuses a recording that got no samples.
    pub(super) fn finish(self) -> Result<()> {
        if self.samples_written == 0 {
            return Err(LengthError::Empty);
        }
        Ok(())
    }
}

pub(in crate::audio) fn maximum_samples(duration: Duration) -> Result<u64> {
    if !(MIN_RECORDING_DURATION..=MAX_RECORDING_DURATION).contains(&duration) {
        return Err(LengthError::InvalidDuration {
            actual: duration,
            minimum: MIN_RECORDING_DURATION,
            maximum: MAX_RECORDING_DURATION,
        });
    }

    Ok(canonical_samples(duration))
}

#[derive(Debug, thiserror::Error)]
pub enum LengthError {
    #[error("recording duration must be between {minimum:?} and {maximum:?}; got {actual:?}")]
    InvalidDuration {
        actual: Duration,
        minimum: Duration,
        maximum: Duration,
    },

    #[error(
        "recording would contain {attempted_samples} samples; maximum is {maximum_samples} samples"
    )]
    LimitExceeded {
        attempted_samples: u64,
        maximum_samples: u64,
    },

    #[error("cannot finish an empty recording")]
    Empty,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_past_its_limit_is_refused() {
        let (_recording, writer) = super::super::recording::ends();
        let mut limited =
            LimitedWriter::new(Duration::from_secs(1), &writer).expect("the limit is valid");

        let error = limited
            .push(&vec![0; CANONICAL_SAMPLE_RATE as usize + 1])
            .expect_err("an oversized recording is refused");

        assert!(matches!(error, LengthError::LimitExceeded { .. }));
    }

    #[test]
    fn a_duration_past_the_wav_format_is_refused() {
        let past_the_format = MAX_RECORDING_DURATION + Duration::from_secs(1);

        assert!(matches!(
            maximum_samples(past_the_format),
            Err(LengthError::InvalidDuration { .. })
        ));
        assert_eq!(
            maximum_samples(MAX_RECORDING_DURATION).expect("the bound itself is allowed"),
            crate::audio::MAX_RECORDING_SAMPLES
        );
    }
}
