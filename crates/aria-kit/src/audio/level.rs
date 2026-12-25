#[cfg(not(target_family = "wasm"))]
use std::collections::VecDeque;

const TARGET_DB: f32 = -36.0;
const MAX_GAIN_DB: f32 = 30.0;
const NOISE_CEILING_DB: f32 = -58.0;
#[cfg(not(target_family = "wasm"))]
const NOISE_WINDOW_FRAMES: usize = 312;
const NOISE_RANK_DIVISOR: usize = 10;
const POWER_FLOOR: f32 = 1e-12;
const ACTIVE_POWER_MIN: f32 = 1e-10;

fn gain_db(peak_power: f32, noise_power: f32) -> f32 {
    if !peak_power.is_finite() || peak_power <= ACTIVE_POWER_MIN || !noise_power.is_finite() {
        return 0.0;
    }
    let to_target = (TARGET_DB - power_db(peak_power)).clamp(0.0, MAX_GAIN_DB);
    let to_ceiling = (NOISE_CEILING_DB - power_db(noise_power)).max(0.0);
    to_target.min(to_ceiling)
}

pub(crate) fn adaptive_power_lift_with_noise(squares: &[f32], press_peak: &mut f32) -> (f32, f32) {
    if squares.is_empty() {
        return (1.0, 0.0);
    }
    let sustained = sustained_peak(squares);
    *press_peak = press_peak.max(sustained);
    let peak = if *press_peak > 0.0 {
        *press_peak
    } else {
        squares.iter().copied().fold(0.0_f32, f32::max)
    };
    let mut powers = squares.to_vec();
    let noise = tenth_percentile_in_place(&mut powers);
    let db = gain_db(peak, noise);
    let lift = if db == 0.0 {
        1.0
    } else {
        10.0_f32.powf(db / 10.0)
    };
    (lift, noise)
}

#[cfg(not(target_family = "wasm"))]
pub(crate) struct AdaptiveLevel {
    noise_window: VecDeque<f32>,
    scratch: Vec<f32>,
    recent: [f32; 3],
    seen: usize,
    press_peak: f32,
}

#[cfg(not(target_family = "wasm"))]
impl AdaptiveLevel {
    pub(crate) fn new() -> Self {
        Self {
            noise_window: VecDeque::with_capacity(NOISE_WINDOW_FRAMES),
            scratch: Vec::with_capacity(NOISE_WINDOW_FRAMES),
            recent: [0.0; 3],
            seen: 0,
            press_peak: 0.0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.noise_window.clear();
        self.recent = [0.0; 3];
        self.seen = 0;
        self.press_peak = 0.0;
    }

    pub(crate) fn push_power_amplitude(&mut self, power: f32) -> f32 {
        let power = if power.is_finite() {
            power.max(0.0)
        } else {
            0.0
        };
        if self.noise_window.len() == NOISE_WINDOW_FRAMES {
            self.noise_window.pop_front();
        }
        self.noise_window.push_back(power);

        self.recent[self.seen % 3] = power;
        self.seen += 1;
        if self.seen >= 3 {
            let sustained = self.recent[0].min(self.recent[1]).min(self.recent[2]);
            self.press_peak = self.press_peak.max(sustained);
        }

        // Include the current frame so an isolated loud click isn't amplified,
        // without latching it into `press_peak`.
        let peak = self.press_peak.max(power);
        self.scratch.clear();
        self.scratch.extend(self.noise_window.iter().copied());
        let noise = tenth_percentile_in_place(&mut self.scratch);
        let db = gain_db(peak, noise);
        if db == 0.0 {
            1.0
        } else {
            10.0_f32.powf(db / 20.0)
        }
    }
}

fn power_db(power: f32) -> f32 {
    10.0 * power.max(POWER_FLOOR).log10()
}

fn sustained_peak(squares: &[f32]) -> f32 {
    squares
        .windows(3)
        .map(|frames| frames[0].min(frames[1]).min(frames[2]))
        .fold(0.0_f32, f32::max)
}

fn tenth_percentile_in_place(powers: &mut [f32]) -> f32 {
    if powers.is_empty() {
        return 0.0;
    }
    let rank = powers.len() / NOISE_RANK_DIVISOR;
    let (_, noise, _) = powers.select_nth_unstable_by(rank, f32::total_cmp);
    *noise
}

#[cfg(test)]
mod tests {
    use super::*;

    fn power_from_db(db: f32) -> f32 {
        10.0_f32.powf(db / 10.0)
    }

    #[cfg(not(target_family = "wasm"))]
    fn feed(level: &mut AdaptiveLevel, frames: usize, db: f32) -> f32 {
        let power = power_from_db(db);
        let mut gain = 1.0;
        for _ in 0..frames {
            gain = level.push_power_amplitude(power);
        }
        gain
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn quiet_speech_in_quiet_room_gets_lifted_toward_target() {
        let mut level = AdaptiveLevel::new();
        feed(&mut level, 20, -80.0);
        let gain_db = 20.0 * level.push_power_amplitude(power_from_db(-60.0)).log10();
        assert!((gain_db - 22.0).abs() < 0.1, "gain_db={gain_db}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_single_loud_click_does_not_disable_gain_for_quiet_speech() {
        let mut level = AdaptiveLevel::new();
        feed(&mut level, 20, -80.0);
        assert!((level.push_power_amplitude(power_from_db(-10.0)) - 1.0).abs() < 1e-4);
        let gain_db = 20.0 * level.push_power_amplitude(power_from_db(-55.0)).log10();
        assert!((gain_db - 19.0).abs() < 0.1, "gain_db={gain_db}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn a_long_pause_after_normal_speech_does_not_boost_background_voice() {
        let mut level = AdaptiveLevel::new();
        feed(&mut level, 10, -23.0);
        feed(&mut level, 400, -75.0);
        let gain = level.push_power_amplitude(power_from_db(-45.0));
        assert!((gain - 1.0).abs() < 1e-4, "gain={gain}");
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn room_noise_at_or_above_ceiling_is_never_lifted() {
        for (room_db, probe_db) in [(-48.0, -48.0), (-55.0, -42.0)] {
            let mut level = AdaptiveLevel::new();
            feed(&mut level, 20, room_db);
            let gain = level.push_power_amplitude(power_from_db(probe_db));
            assert!((gain - 1.0).abs() < 1e-4, "room_db={room_db}, gain={gain}");
        }
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn reset_clears_press_peak_for_next_press() {
        let mut level = AdaptiveLevel::new();
        feed(&mut level, 10, -20.0);
        level.reset();
        feed(&mut level, 20, -80.0);
        let gain = level.push_power_amplitude(power_from_db(-55.0));
        assert!(20.0 * gain.log10() > 18.0);
    }

    #[test]
    fn non_finite_powers_produce_unity_gain() {
        let (lift_nan, _) = adaptive_power_lift_with_noise(&[f32::NAN; 4], &mut 0.0);
        let (lift_inf, _) = adaptive_power_lift_with_noise(&[f32::INFINITY; 4], &mut 0.0);
        assert_eq!(lift_nan, 1.0);
        assert_eq!(lift_inf, 1.0);

        #[cfg(not(target_family = "wasm"))]
        {
            let mut level = AdaptiveLevel::new();
            assert!((level.push_power_amplitude(f32::NAN) - 1.0).abs() < 1e-6);
            assert!((level.push_power_amplitude(f32::INFINITY) - 1.0).abs() < 1e-6);
        }
    }
}
