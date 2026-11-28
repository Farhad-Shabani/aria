//! The Silero model behind [`VoiceActivityDetector`]. The model is bundled,
//! so any capture source can use it without a configured path.

mod model;

use std::ops::Range;

use model::{Carry, FRAME_SAMPLES, Model};

use super::{SPEECH_THRESHOLD, VoiceActivityDetector, VoiceActivityError};
use crate::audio::f32_from_pcm16;

/// What counts as speech when the question is *when* somebody spoke, not what
/// to feed a model. A timeline loses more from a skipped frame than from an
/// extra one, so it takes frames [`SPEECH_THRESHOLD`] would refuse. On AMI
/// ES2004a, 0.5 leaves 35% of the speech unaccounted for, and 0.1 leaves 27%.
/// Below 0.1, noise starts getting a speaker's name.
const TIMELINE_THRESHOLD: f32 = 0.1;
/// How far a speech run reaches past the frames that scored as speech. The
/// model misses quiet onsets and trailing consonants, which is where a word
/// gets cut in half.
const EDGE_PAD_SAMPLES: usize = 1_600;

/// The bundled Silero VAD model, scoring 16 kHz audio for speech.
///
/// It answers two ways:
/// - As a [`VoiceActivityDetector`], it scores a stream one frame at a time:
///   [`VoiceActivityDetector::FRAME_SAMPLES`] i16 samples per call. The model
///   carries state from frame to frame until
///   [`reset`](VoiceActivityDetector::reset).
/// - [`speech_regions`](Self::speech_regions) and [`speech`](Self::speech)
///   score a whole window of f32 samples in −1..1, of any length.
///
/// Both ways share one carried state. A window call starts it over and leaves
/// it at the window's end, so a stream fed frame by frame loses its place.
pub struct SileroVad {
    model: Model,
    carry: Carry,
}

impl SileroVad {
    /// Scores one silent frame, so a broken model fails here rather than on
    /// first use.
    pub fn load() -> Result<Self, VoiceActivityError> {
        let mut vad = Self {
            model: Model::load()?,
            carry: Carry::new(),
        };
        vad.score()?;
        vad.carry.reset();
        Ok(vad)
    }

    /// Where the voice is inside a window, as sample ranges within it. It
    /// answers *when* somebody spoke, not what they said.
    ///
    /// A frame counts as speech at a lower score than [`SPEECH_THRESHOLD`], and
    /// each range widens on both sides to keep the edges of words. A range
    /// never grows past the middle of the silence before its neighbour, or
    /// past the window.
    ///
    /// It starts the carried state over first, as [`SileroVad`] describes.
    pub fn speech_regions(
        &mut self,
        window: &[f32],
    ) -> Result<Vec<Range<usize>>, VoiceActivityError> {
        let scores = self.scores(window)?;
        Ok(regions(&scores, window))
    }

    /// Where the voice is inside a window, and its speech samples, from one
    /// pass over the model. The samples keep [`SPEECH_THRESHOLD`] and no
    /// padding, since padding would mix silence back into audio meant for a
    /// model.
    ///
    /// It starts the carried state over first, as [`SileroVad`] describes.
    pub fn speech(&mut self, window: &[f32]) -> Result<Speech, VoiceActivityError> {
        let scores = self.scores(window)?;
        Ok(Speech {
            regions: regions(&scores, window),
            samples: runs_at(&scores, SPEECH_THRESHOLD)
                .into_iter()
                .flat_map(|run| window[run].iter().copied())
                .collect(),
        })
    }

    /// Each frame's speech probability, with the samples it covers. The last
    /// frame is zero-padded rather than dropped, because a word gets cut off
    /// there.
    fn scores(&mut self, window: &[f32]) -> Result<Vec<(Range<usize>, f32)>, VoiceActivityError> {
        self.carry.reset();
        let mut scores = Vec::with_capacity(window.len().div_ceil(FRAME_SAMPLES));
        for (index, samples) in window.chunks(FRAME_SAMPLES).enumerate() {
            let at = index * FRAME_SAMPLES;
            let frame = self.carry.frame_mut();
            frame[..samples.len()].copy_from_slice(samples);
            frame[samples.len()..].fill(0.0);
            scores.push((at..at + samples.len(), self.score()?));
        }
        Ok(scores)
    }

    /// Scores the frame in the carry, then moves the carry past it. A
    /// failure leaves the carry as it was, so retrying the frame doesn't score
    /// it twice in the model's history.
    fn score(&mut self) -> Result<f32, VoiceActivityError> {
        let output = self.model.run(&self.carry)?;
        self.carry.advance(&output);
        Ok(output.probability())
    }
}

/// What [`SileroVad::speech`] found in a window.
pub struct Speech {
    /// Where the voice is, as [`SileroVad::speech_regions`] gives it.
    pub regions: Vec<Range<usize>>,
    /// The samples of every frame scoring at [`SPEECH_THRESHOLD`] or above, in
    /// order, unpadded.
    pub samples: Vec<f32>,
}

fn regions(scores: &[(Range<usize>, f32)], window: &[f32]) -> Vec<Range<usize>> {
    widen(&runs_at(scores, TIMELINE_THRESHOLD), window.len())
}

/// The runs of consecutive frames scoring at or above `threshold`. Adjacent
/// frames merge into one run.
fn runs_at(scores: &[(Range<usize>, f32)], threshold: f32) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (frame, probability) in scores {
        if *probability < threshold {
            continue;
        }
        match runs.last_mut() {
            Some(open) if open.end == frame.start => open.end = frame.end,
            _ => runs.push(frame.clone()),
        }
    }
    runs
}

impl VoiceActivityDetector for SileroVad {
    const FRAME_SAMPLES: usize = FRAME_SAMPLES;

    fn reset(&mut self) {
        self.carry.reset();
    }

    fn probability(&mut self, samples: &[i16]) -> Result<f32, VoiceActivityError> {
        if samples.len() != FRAME_SAMPLES {
            return Err(VoiceActivityError::InvalidFrameLength {
                actual_samples: samples.len(),
                expected_samples: FRAME_SAMPLES,
            });
        }
        for (destination, &sample) in self.carry.frame_mut().iter_mut().zip(samples) {
            *destination = f32_from_pcm16(sample);
        }
        self.score()
    }
}

/// Grows each run by `EDGE_PAD_SAMPLES`, but never past the midpoint of the
/// silence separating it from its neighbour. Two runs that grew into one
/// would carry one speaker's name across the silence between them, the
/// likeliest place for the speaker to change.
fn widen(runs: &[Range<usize>], window_samples: usize) -> Vec<Range<usize>> {
    runs.iter()
        .enumerate()
        .map(|(index, run)| {
            let behind = match index.checked_sub(1).map(|prior| &runs[prior]) {
                Some(prior) => (run.start - prior.end) / 2,
                None => run.start,
            };
            let ahead = match runs.get(index + 1) {
                Some(next) => (next.start - run.end) / 2,
                None => window_samples - run.end,
            };
            (run.start - behind.min(EDGE_PAD_SAMPLES))..(run.end + ahead.min(EDGE_PAD_SAMPLES))
        })
        .collect()
}

#[cfg(test)]
mod widen_tests {
    use super::*;

    fn runs<const N: usize>(bounds: [(usize, usize); N]) -> Vec<Range<usize>> {
        bounds.into_iter().map(|(start, end)| start..end).collect()
    }

    #[test]
    fn a_lone_run_grows_by_the_full_pad() {
        let widened = widen(&runs([(10_000, 20_000)]), 40_000);
        let expected = runs([(10_000 - EDGE_PAD_SAMPLES, 20_000 + EDGE_PAD_SAMPLES)]);
        assert_eq!(widened, expected);
    }

    #[test]
    fn two_close_runs_split_the_silence_between_them_and_stay_apart() {
        let widened = widen(&runs([(0, 1_000), (1_400, 2_000)]), 10_000);
        assert_eq!(widened[0].end, 1_200);
        assert_eq!(widened[1].start, 1_200);
    }

    #[test]
    fn a_run_never_grows_past_the_window() {
        assert_eq!(widen(&runs([(0, 1_000)]), 1_200), runs([(0, 1_200)]));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEECH_WAV: &[u8] = include_bytes!("../../../tests/fixtures/speech.wav");

    fn speech() -> Vec<i16> {
        hound::WavReader::new(SPEECH_WAV)
            .expect("the fixture is a WAV")
            .into_samples::<i16>()
            .collect::<Result<_, _>>()
            .expect("the fixture is 16-bit PCM")
    }

    #[test]
    fn a_window_scores_from_a_fresh_start_as_frames_do() {
        let samples = speech();
        let mut fresh = SileroVad::load().expect("the bundled model loads");
        let frames: Vec<f32> = samples
            .chunks(FRAME_SAMPLES)
            .map(|chunk| {
                let mut padded = [0; FRAME_SAMPLES];
                padded[..chunk.len()].copy_from_slice(chunk);
                fresh.probability(&padded).expect("the frame scores")
            })
            .collect();

        let mut vad = SileroVad::load().expect("the bundled model loads");
        vad.probability(&[i16::MAX; FRAME_SAMPLES])
            .expect("the frame scores");
        let window: Vec<f32> = samples.iter().copied().map(f32_from_pcm16).collect();
        let scores: Vec<f32> = vad
            .scores(&window)
            .expect("the window scores")
            .into_iter()
            .map(|(_, score)| score)
            .collect();
        assert_eq!(scores, frames);
    }
}
