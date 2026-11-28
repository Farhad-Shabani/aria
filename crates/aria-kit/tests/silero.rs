//! Silero's scores on fixture audio, pinned to what the `silero` crate,
//! version 0.6.0, gave on the same runtime and session settings. A score that
//! moves means the model changed. Never re-record the `.scores` files to hide
//! that.
#![cfg(not(target_family = "wasm"))]

use aria_kit::audio::f32_from_pcm16;
use aria_kit::voice_activity::{SileroVad, VoiceActivityDetector, VoiceActivityError};

const FRAME: usize = <SileroVad as VoiceActivityDetector>::FRAME_SAMPLES;
/// The golden files were recorded on an Apple Silicon Mac, where scores match
/// exactly. ONNX Runtime's x86_64 kernels round differently, by up to 2e-7 where
/// measured. The tolerance leaves room for other x86 kernels, and stays far
/// below 0.005, the closest any golden score comes to a speech threshold.
const TOLERANCE: f32 = if cfg!(all(target_arch = "aarch64", target_os = "macos")) {
    0.0
} else {
    1e-5
};

struct Fixture {
    wav: &'static [u8],
    scores: &'static str,
}

const SPEECH: Fixture = Fixture {
    wav: include_bytes!("fixtures/speech.wav"),
    scores: include_str!("fixtures/speech.scores"),
};

const SILENCE: Fixture = Fixture {
    wav: include_bytes!("fixtures/silence.wav"),
    scores: include_str!("fixtures/silence.scores"),
};

impl Fixture {
    fn samples(&self) -> Vec<i16> {
        hound::WavReader::new(self.wav)
            .expect("the fixture is a WAV")
            .into_samples::<i16>()
            .collect::<Result<_, _>>()
            .expect("the fixture is 16-bit PCM")
    }

    fn scores(&self) -> Vec<f32> {
        self.scores
            .lines()
            .map(|line| line.parse().expect("each line is one score"))
            .collect()
    }
}

fn vad() -> SileroVad {
    SileroVad::load().expect("the bundled model loads")
}

/// Scores every frame, the last one zero-padded, as the golden files were
/// recorded.
fn score(vad: &mut SileroVad, samples: &[i16]) -> Vec<f32> {
    samples
        .chunks(FRAME)
        .map(|frame| {
            let mut padded = [0; FRAME];
            padded[..frame.len()].copy_from_slice(frame);
            vad.probability(&padded).expect("the frame scores")
        })
        .collect()
}

#[test]
fn every_frame_scores_what_silero_0_6_gave() {
    for fixture in [SPEECH, SILENCE] {
        let mut vad = vad();
        let scores = score(&mut vad, &fixture.samples());
        let golden = fixture.scores();
        assert_eq!(scores.len(), golden.len());
        for (frame, (score, golden)) in scores.iter().zip(&golden).enumerate() {
            assert!(
                (score - golden).abs() <= TOLERANCE,
                "frame {frame} scored {score}, golden {golden}"
            );
        }
    }
}

#[test]
fn a_reset_stream_scores_a_file_as_it_did_the_first_time() {
    let samples = SPEECH.samples();
    let mut vad = vad();
    let first = score(&mut vad, &samples);
    vad.reset();
    assert_eq!(score(&mut vad, &samples), first);
}

#[test]
fn speech_regions_end_within_audio_that_stops_mid_frame() {
    // Cut inside the speech, so the zero-padded last frame scores as speech.
    let length = 30 * FRAME + 200;
    let audio: Vec<f32> = SPEECH.samples()[..length]
        .iter()
        .copied()
        .map(f32_from_pcm16)
        .collect();
    let mut vad = vad();
    let regions = vad.speech_regions(&audio).expect("the window scores");
    assert_eq!(regions.last().map(|region| region.end), Some(length));
}

#[test]
fn a_frame_one_sample_short_is_rejected() {
    let mut vad = vad();
    let error = vad.probability(&[0; FRAME - 1]).unwrap_err();
    assert!(matches!(
        error,
        VoiceActivityError::InvalidFrameLength {
            actual_samples: 511,
            expected_samples: 512,
        }
    ));
}
