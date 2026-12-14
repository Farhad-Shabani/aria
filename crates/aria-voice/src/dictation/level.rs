//! How loud the microphone is, while a press records.

use std::sync::Arc;

use aria_kit::audio::{RecordingReader, canonical_samples};

use super::{DictationEventEmitter, DictationStage, ExecutionControl, Loudness, RecordingId};
use crate::level::{FRAME_SAMPLES, Meter, Reading, Scale};

/// -50 dBFS, in RMS. Silero starts to miss speech whose loudest 100 ms falls
/// near -53 dBFS, so this warns with a few decibels to spare.
const TOO_QUIET_RMS: f32 = 0.003_162;

/// Meter frames a recording stays quiet before the pill says so: one second,
/// long enough for a person to draw breath and start.
const TOO_QUIET_FRAMES: u64 = canonical_samples(std::time::Duration::from_secs(1)) / FRAME_SAMPLES;

/// One press worth of levels. Ends when capture does, or when the press is
/// cancelled.
pub(crate) fn meter(
    recording: &RecordingReader,
    control: &Arc<ExecutionControl>,
    events: &DictationEventEmitter,
) -> Meter {
    let id = control.recording_id();
    let control = Arc::clone(control);
    let events = events.clone();
    let mut quiet = QuietWatch::default();
    Meter::watching(
        recording,
        Scale::Microphone,
        "aria-dictation-level",
        move || control.is_cancelled(),
        move |reading: Reading| {
            events.emit(MicLevel {
                recording: id,
                level: reading.level,
            });
            if let Some(loudness) = quiet.hear(reading.rms) {
                events.emit(DictationStage::Loudness { id, loudness });
            }
        },
    )
}

/// How loud the microphone is right now, from silent to pinned.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicLevel {
    pub recording: RecordingId,
    /// 0 at the noise floor, 1 at loud speech.
    pub level: f32,
}

/// Whether a recording is too quiet, judged on the meter's frames, two to a
/// 100 ms window.
#[derive(Default)]
struct QuietWatch {
    frames: u64,
    last_rms: Option<f32>,
    /// `None` until the recording turns too quiet or audible.
    loudness: Option<Loudness>,
}

impl QuietWatch {
    /// Takes the next frame's RMS. Returns the loudness when it changes.
    fn hear(&mut self, rms: f32) -> Option<Loudness> {
        self.frames += 1;
        let window = self
            .last_rms
            .map_or(rms, |last| ((last * last + rms * rms) / 2.0).sqrt());
        self.last_rms = Some(rms);
        match self.loudness {
            Some(Loudness::Audible) => None,
            was if window > TOO_QUIET_RMS => {
                self.loudness = Some(Loudness::Audible);
                (was == Some(Loudness::TooQuiet)).then_some(Loudness::Audible)
            }
            None if self.frames >= TOO_QUIET_FRAMES => {
                self.loudness = Some(Loudness::TooQuiet);
                self.loudness
            }
            None | Some(Loudness::TooQuiet) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second of meter frames, worked out apart from the code under test.
    const SECOND: u64 = 16_000 / FRAME_SAMPLES;
    const ROOM: f32 = 0.000_3;
    const VOICE: f32 = 0.05;

    fn heard(watch: &mut QuietWatch, rms: f32, frames: u64) -> Vec<Loudness> {
        (0..frames).filter_map(|_| watch.hear(rms)).collect()
    }

    #[test]
    fn a_quiet_first_second_turns_too_quiet_until_a_voice_arrives() {
        let mut watch = QuietWatch::default();
        assert!(heard(&mut watch, ROOM, SECOND - 1).is_empty());
        assert_eq!(heard(&mut watch, ROOM, 1), [Loudness::TooQuiet]);
        assert!(heard(&mut watch, ROOM, SECOND).is_empty());
        assert_eq!(heard(&mut watch, VOICE, 2), [Loudness::Audible]);
    }

    #[test]
    fn a_recording_once_audible_never_turns_too_quiet() {
        let mut watch = QuietWatch::default();
        assert!(heard(&mut watch, VOICE, 2).is_empty());
        assert!(heard(&mut watch, ROOM, 10 * SECOND).is_empty());
    }

    #[test]
    fn the_line_sits_at_minus_fifty_dbfs_over_a_hundred_milliseconds() {
        let mut under = QuietWatch::default();
        assert_eq!(heard(&mut under, 0.003_1, SECOND), [Loudness::TooQuiet]);

        let mut over = QuietWatch::default();
        assert!(heard(&mut over, 0.003_2, SECOND).is_empty());

        // A 50 ms click averaged with the room around it stays under.
        let mut click = QuietWatch::default();
        click.hear(ROOM);
        click.hear(0.004);
        assert_eq!(heard(&mut click, ROOM, SECOND), [Loudness::TooQuiet]);
    }
}
