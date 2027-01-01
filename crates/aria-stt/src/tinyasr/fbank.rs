//! Kaldi log mel filterbank features, as icefall trains its models on them.
//!
//! The model learned on these exact settings: Kaldi's defaults except where
//! icefall changes them. Samples are between -1 and 1, the window is Povey's,
//! and there is no dither and no normalization after the log.

use std::f64::consts::TAU;
use std::sync::{Arc, LazyLock};

use realfft::{RealFftPlanner, RealToComplex};

pub(super) const MEL_BINS: usize = 80;
pub(super) const FRAME_SHIFT: usize = 160;
const FRAME_LENGTH: usize = 400;
const PADDED_LENGTH: usize = 512;
const FFT_BINS: usize = PADDED_LENGTH / 2;
const SAMPLE_RATE: f64 = 16_000.0;
const LOW_HZ: f64 = 20.0;
const HIGH_HZ: f64 = 7_600.0;
const PREEMPHASIS: f32 = 0.97;

struct Plan {
    fft: Arc<dyn RealToComplex<f32>>,
    window: [f32; FRAME_LENGTH],
    filters: Vec<Filter>,
}

/// One mel triangle: the first transform bin it covers, then a weight per bin.
struct Filter {
    first: usize,
    weights: Vec<f32>,
}

static PLAN: LazyLock<Plan> = LazyLock::new(|| Plan {
    fft: RealFftPlanner::new().plan_fft_forward(PADDED_LENGTH),
    window: std::array::from_fn(|at| {
        let hann = 0.5 - 0.5 * (TAU * at as f64 / (FRAME_LENGTH - 1) as f64).cos();
        hann.powf(0.85) as f32
    }),
    filters: filters(),
});

/// `[frames, MEL_BINS]` in row order, over at least half a frame of samples.
pub(super) fn fbank(samples: &[f32]) -> Vec<f32> {
    let frames = (samples.len() + FRAME_SHIFT / 2) / FRAME_SHIFT;
    let plan = &*PLAN;
    let mut input = plan.fft.make_input_vec();
    let mut spectrum = plan.fft.make_output_vec();
    let mut scratch = plan.fft.make_scratch_vec();
    let mut power = [0.0_f32; FFT_BINS];
    let mut features = Vec::with_capacity(frames * MEL_BINS);
    for frame in 0..frames {
        let center = frame * FRAME_SHIFT + FRAME_SHIFT / 2;
        let audio = &mut input[..FRAME_LENGTH];
        for (offset, value) in audio.iter_mut().enumerate() {
            *value = samples[mirrored(center + offset, samples.len())];
        }
        let mean = audio.iter().sum::<f32>() / FRAME_LENGTH as f32;
        for value in audio.iter_mut() {
            *value -= mean;
        }
        // Backwards, so each sample still sees its untouched predecessor.
        for at in (1..FRAME_LENGTH).rev() {
            audio[at] -= PREEMPHASIS * audio[at - 1];
        }
        audio[0] -= PREEMPHASIS * audio[0];
        for (value, weight) in audio.iter_mut().zip(&plan.window) {
            *value *= weight;
        }
        input[FRAME_LENGTH..].fill(0.0);
        plan.fft
            .process_with_scratch(&mut input, &mut spectrum, &mut scratch)
            .expect("buffer lengths come from the plan");
        for (into, value) in power.iter_mut().zip(&spectrum) {
            *into = value.norm_sqr();
        }
        features.extend(plan.filters.iter().map(|filter| {
            filter
                .weights
                .iter()
                .zip(&power[filter.first..])
                .map(|(weight, power)| weight * power)
                .sum::<f32>()
                .max(f32::EPSILON)
                .ln()
        }));
    }
    features
}

/// The sample a frame reads at `at`, which counts from half a frame before the
/// recording. Past either edge, the audio repeats backwards.
fn mirrored(at: usize, len: usize) -> usize {
    match at.checked_sub(FRAME_LENGTH / 2) {
        None => FRAME_LENGTH / 2 - 1 - at,
        Some(at) if at >= len => 2 * len - 1 - at,
        Some(at) => at,
    }
}

fn filters() -> Vec<Filter> {
    let mel = |hz: f64| 1127.0 * (1.0 + hz / 700.0).ln();
    let low = mel(LOW_HZ);
    let step = (mel(HIGH_HZ) - low) / (MEL_BINS + 1) as f64;
    (0..MEL_BINS)
        .map(|bin| {
            let left = low + bin as f64 * step;
            let right = left + 2.0 * step;
            let weights: Vec<(usize, f32)> = (0..FFT_BINS)
                .map(|at| (at, mel(at as f64 * SAMPLE_RATE / PADDED_LENGTH as f64)))
                .filter(|(_, mel)| *mel > left && *mel < right)
                .map(|(at, mel)| (at, ((mel - left).min(right - mel) / step) as f32))
                .collect();
            Filter {
                first: weights.first().map_or(0, |(at, _)| *at),
                weights: weights.into_iter().map(|(_, weight)| weight).collect(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two tones over 8,040 samples, so the last frame reads past the end.
    fn probe_signal() -> Vec<f32> {
        (0..8_040)
            .map(|at| {
                let seconds = f64::from(at) / SAMPLE_RATE;
                (0.5 * (TAU * 440.0 * seconds).sin() + 0.25 * (TAU * 1_000.0 * seconds).sin())
                    as f32
            })
            .collect()
    }

    /// Expected values come from kaldi-native-fbank 1.24 with `snip_edges`
    /// off, `high_freq` -400 and dither 0 over the same signal.
    #[test]
    fn features_match_kaldi_inside_the_recording_and_at_its_edges() {
        let features = fbank(&probe_signal());

        assert_eq!(features.len(), 50 * MEL_BINS);
        for (frame, bin, expected) in KALDI {
            let actual = features[frame * MEL_BINS + bin];
            assert!(
                (actual - expected).abs() < 5e-3,
                "frame {frame} bin {bin}: {actual} vs {expected}"
            );
        }
    }

    const KALDI: [(usize, usize, f32); 10] = [
        (0, 0, -4.1797),
        (0, 17, 1.07514),
        (0, 79, -6.1519),
        (1, 5, -9.50541),
        (24, 0, -10.6183),
        (24, 17, -2.51206),
        (24, 40, -13.3397),
        (24, 79, -15.9424),
        (49, 3, -4.73105),
        (49, 79, -11.2813),
    ];
}
