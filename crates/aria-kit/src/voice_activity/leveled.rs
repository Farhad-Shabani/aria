use crate::audio::{AdaptiveLevel, PCM_SCALE, f32_from_pcm16};

use super::{VoiceActivityDetector, VoiceActivityError};

/// Wraps a [`VoiceActivityDetector`] with press-scoped adaptive leveling so
/// quiet microphones and soft-spoken users are heard without lifting loud rooms
/// or boosting background voices during pauses.
pub struct LeveledVad<V> {
    inner: V,
    level: AdaptiveLevel,
    scaled: Vec<i16>,
}

impl<V: VoiceActivityDetector> LeveledVad<V> {
    pub fn new(inner: V) -> Self {
        Self {
            inner,
            level: AdaptiveLevel::new(),
            scaled: Vec::with_capacity(V::FRAME_SAMPLES),
        }
    }
}

impl<V: VoiceActivityDetector> VoiceActivityDetector for LeveledVad<V> {
    const FRAME_SAMPLES: usize = V::FRAME_SAMPLES;

    fn reset(&mut self) {
        self.level.reset();
        self.inner.reset();
    }

    fn probability(&mut self, samples: &[i16]) -> Result<f32, VoiceActivityError> {
        if samples.len() != V::FRAME_SAMPLES {
            return self.inner.probability(samples);
        }
        let power = samples
            .iter()
            .map(|&sample| {
                let value = f32_from_pcm16(sample);
                value * value
            })
            .sum::<f32>()
            / samples.len() as f32;
        let gain = self.level.push_power_amplitude(power);
        if (gain - 1.0).abs() < 1e-4 {
            return self.inner.probability(samples);
        }
        self.scaled.clear();
        self.scaled.extend(samples.iter().map(|&sample| {
            (f32::from(sample) * gain)
                .round()
                .clamp(-PCM_SCALE, PCM_SCALE - 1.0) as i16
        }));
        self.inner.probability(&self.scaled)
    }
}
