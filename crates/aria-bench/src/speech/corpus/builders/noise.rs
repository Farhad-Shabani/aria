//! Manifest order determines which noise each recording receives.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aria_kit::audio::{Clip, canonical_samples, read_wav, write_wav};
use rand_chacha::{ChaCha8Rng, rand_core::SeedableRng};
use rand_distr::{Distribution, StandardNormal};

use super::BuildError;

const OPENING_STEP: u64 = canonical_samples(Duration::from_secs(30));

pub(super) fn lead_in() -> impl FnMut(usize, &Path, &Path) -> Result<(), BuildError> {
    let mut rng = ChaCha8Rng::seed_from_u64(7);
    let length = canonical_samples(Duration::from_secs(3)) as usize;
    let opening = canonical_samples(Duration::from_millis(100)) as usize;
    move |_, path, to| {
        let speech = read_wav(path)?.into_canonical()?;
        let samples = speech.samples();
        let rms = power(&samples[..samples.len().min(opening)]).sqrt();
        let mut recording = Vec::with_capacity(length + samples.len());
        recording.resize_with(length, || {
            let sample: f64 = StandardNormal.sample(&mut rng);
            (sample * rms) as f32
        });
        recording.extend_from_slice(samples);
        Ok(write_wav(to, &Clip::canonical(recording))?)
    }
}

pub(super) struct Mixer {
    noises: Vec<Noise>,
    snr_db: f64,
}

impl Mixer {
    pub(super) fn load(mut recordings: Vec<PathBuf>, snr_db: f64) -> Result<Self, BuildError> {
        if recordings.is_empty() {
            return Err(BuildError::NoNoise);
        }
        recordings.sort();
        let noises = recordings
            .into_iter()
            .map(|path| {
                let samples = read_wav(&path)?.into_canonical()?.into_samples();
                if power(&samples) == 0.0 {
                    return Err(BuildError::SilentNoise { path });
                }
                Ok(Noise { path, samples })
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { noises, snr_db })
    }

    pub(super) fn mix(&self, position: usize, speech: &Path, to: &Path) -> Result<(), BuildError> {
        let speech = read_wav(speech)?.into_canonical()?;
        let noise = &self.noises[position % self.noises.len()];
        let window: Vec<f32> = noise
            .cycle_from(position)
            .take(speech.samples().len())
            .collect();
        if power(&window) == 0.0 {
            return Err(BuildError::SilentNoise {
                path: noise.path.clone(),
            });
        }
        let mixed = mix(speech.samples(), &window, self.snr_db);
        Ok(write_wav(to, &Clip::canonical(mixed))?)
    }
}

struct Noise {
    path: PathBuf,
    samples: Vec<f32>,
}

impl Noise {
    fn cycle_from(&self, position: usize) -> impl Iterator<Item = f32> + '_ {
        let start = (position * OPENING_STEP as usize) % self.samples.len();
        self.samples.iter().copied().cycle().skip(start)
    }
}

/// Scaling the whole mix prevents clipping without changing the signal-to-noise ratio.
fn mix(speech: &[f32], noise: &[f32], snr_db: f64) -> Vec<f32> {
    let gain = gain_for_snr(power(speech), power(noise), snr_db);
    let mut mixed: Vec<f32> = speech
        .iter()
        .zip(noise)
        .map(|(speech, noise)| speech + gain * noise)
        .collect();
    let peak = mixed
        .iter()
        .fold(0f32, |peak, sample| peak.max(sample.abs()));
    if peak > 1.0 {
        for sample in &mut mixed {
            *sample /= peak;
        }
    }
    mixed
}

fn gain_for_snr(speech_power: f64, noise_power: f64, snr_db: f64) -> f32 {
    (speech_power / noise_power * 10f64.powf(-snr_db / 10.0)).sqrt() as f32
}

fn power(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples
        .iter()
        .map(|&sample| f64::from(sample) * f64::from(sample))
        .sum::<f64>()
        / samples.len() as f64
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use tempfile::TempDir;

    use super::*;

    fn tone(amplitude: f32, samples: usize) -> Vec<f32> {
        (0..samples)
            .map(|index| amplitude * (TAU * index as f32 / 40.0).sin())
            .collect()
    }

    fn measured_snr_db(speech: &[f32], mixed: &[f32]) -> f64 {
        let added: Vec<f32> = mixed
            .iter()
            .zip(speech)
            .map(|(mixed, speech)| mixed - speech)
            .collect();
        10.0 * (power(speech) / power(&added)).log10()
    }

    #[test]
    fn the_mix_lands_on_the_requested_snr() {
        let speech = tone(0.3, 4_000);
        let noise = tone(0.01, 4_000);
        for snr_db in [20.0, 10.0, 0.0, -5.0] {
            let mixed = mix(&speech, &noise, snr_db);
            assert!(
                (measured_snr_db(&speech, &mixed) - snr_db).abs() < 0.01,
                "{snr_db} dB"
            );
        }
    }

    #[test]
    fn later_positions_open_the_noise_further_in() {
        let step = OPENING_STEP as usize;
        let noise = Noise {
            path: PathBuf::new(),
            samples: (0..3 * step).map(|index| index as f32).collect(),
        };
        assert_eq!(noise.cycle_from(0).next(), Some(0.0));
        assert_eq!(noise.cycle_from(1).next(), Some(step as f32));
        assert_eq!(noise.cycle_from(3).next(), Some(0.0));
    }

    #[test]
    fn each_position_takes_the_next_noise_in_name_order() {
        let root = TempDir::new().expect("a temp dir");
        let noise = root.path().join("noise");
        std::fs::create_dir_all(&noise).unwrap();
        write_wav(noise.join("a.wav"), &Clip::canonical(tone(0.2, 8_000))).unwrap();
        let square: Vec<f32> = (0..8_000)
            .map(|index| if index % 2 == 0 { 0.3 } else { -0.3 })
            .collect();
        write_wav(noise.join("b.wav"), &Clip::canonical(square)).unwrap();
        let speech = tone(0.5, 16_000);
        let clean = root.path().join("clean.wav");
        write_wav(&clean, &Clip::canonical(speech.clone())).unwrap();
        let mixer = Mixer::load(vec![noise.join("b.wav"), noise.join("a.wav")], 10.0).unwrap();

        let added: Vec<Vec<f32>> = (0..3)
            .map(|position| {
                let mixed = root.path().join(format!("{position}.wav"));
                mixer.mix(position, &clean, &mixed).unwrap();
                let mixed = read_wav(&mixed).unwrap().into_samples();
                let snr = measured_snr_db(&speech, &mixed);
                assert!((snr - 10.0).abs() < 0.1, "position {position}: {snr} dB");
                mixed.iter().zip(&speech).map(|(m, s)| m - s).collect()
            })
            .collect();

        let is_sine = |noise: &[f32]| noise[0].abs() < 1e-3 && noise[10] > 0.01;
        let is_square = |noise: &[f32]| noise[0] > 0.01 && (noise[0] + noise[1]).abs() < 1e-3;
        assert!(is_sine(&added[0]), "position 0 takes a.wav");
        assert!(is_square(&added[1]), "position 1 takes b.wav");
        assert!(is_sine(&added[2]), "position 2 wraps back to a.wav");
    }

    #[test]
    fn a_mix_that_would_clip_is_brought_down_to_full_scale() {
        let speech = tone(0.9, 16_000);
        let noise: Vec<f32> = (0..16_000)
            .map(|index| if index % 2 == 0 { 0.9 } else { -0.9 })
            .collect();

        let mixed = mix(&speech, &noise, 0.0);

        let peak = mixed
            .iter()
            .fold(0f32, |peak, sample| peak.max(sample.abs()));
        assert!((peak - 1.0).abs() < 1e-6, "peak {peak}");
        assert!(power(&mixed) > 0.3, "still full scale, not merely quiet");
    }

    #[test]
    fn silent_noise_is_refused() {
        let root = TempDir::new().expect("a temp dir");
        write_wav(
            root.path().join("flat.wav"),
            &Clip::canonical(vec![0.0; 100]),
        )
        .unwrap();
        let error = Mixer::load(vec![root.path().join("flat.wav")], 10.0)
            .err()
            .expect("silence is an error");
        assert!(matches!(error, BuildError::SilentNoise { .. }), "{error}");
    }
}
