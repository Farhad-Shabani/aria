const WHISPER_FRAME_SAMPLES: usize = 512;
const WHISPER_MIN_FRAMES: usize = 6;
const WHISPER_FLOOR_DB: f32 = -65.0;
const WHISPER_DYNAMIC_RANGE_DB: f32 = 20.5;
const POWER_FLOOR: f32 = 1e-12;

pub(super) fn has_unvoiced_speech(samples: &[f32]) -> bool {
    if samples.len() < WHISPER_FRAME_SAMPLES * WHISPER_MIN_FRAMES + 2 {
        return false;
    }
    let frames = (samples.len() - 2) / WHISPER_FRAME_SAMPLES;
    let mut frame_db = Vec::with_capacity(frames);
    // Second-difference high-pass keeps whisper fricatives while rejecting hum.
    for frame in 0..frames {
        let base = frame * WHISPER_FRAME_SAMPLES;
        let mut sum = 0.0_f32;
        for i in 0..WHISPER_FRAME_SAMPLES {
            let hp = samples[base + i + 2] - 2.0 * samples[base + i + 1] + samples[base + i];
            sum += hp * hp;
        }
        frame_db.push(power_db(sum / WHISPER_FRAME_SAMPLES as f32));
    }
    let mut sustained: Vec<f32> = frame_db
        .windows(3)
        .map(|w| w[0].min(w[1]).min(w[2]))
        .collect();
    let p95 = percentile_in_place(&mut sustained, 95, 100);
    if p95 <= WHISPER_FLOOR_DB {
        return false;
    }
    let p15 = percentile_in_place(&mut frame_db, 15, 100);
    p95 - p15 >= WHISPER_DYNAMIC_RANGE_DB
}

fn power_db(power: f32) -> f32 {
    10.0 * power.max(POWER_FLOOR).log10()
}

fn percentile_in_place(values: &mut [f32], num: usize, den: usize) -> f32 {
    let rank = ((values.len() - 1) * num) / den;
    let (_, value, _) = values.select_nth_unstable_by(rank, f32::total_cmp);
    *value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unvoiced_speech_detector_separates_modulated_fricatives_from_steady_noise_and_clicks() {
        let steady: Vec<f32> = (0..16_000)
            .map(|i| if i % 2 == 0 { 0.01 } else { -0.01 })
            .collect();
        assert!(!has_unvoiced_speech(&steady));

        let mut click = vec![0.0001_f32; 16_000];
        for (i, sample) in click[4_096..4_608].iter_mut().enumerate() {
            *sample = if i % 2 == 0 { 0.3 } else { -0.3 };
        }
        assert!(!has_unvoiced_speech(&click));

        let mut whisper = vec![0.0002_f32; 32_000];
        for burst in [4_000..8_000, 14_000..19_000, 24_000..28_000] {
            for (i, sample) in whisper[burst].iter_mut().enumerate() {
                *sample = if i % 2 == 0 { 0.04 } else { -0.04 };
            }
        }
        assert!(has_unvoiced_speech(&whisper));
    }
}
