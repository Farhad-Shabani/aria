use std::collections::VecDeque;
use std::time::Duration;

use crate::audio::{canonical_samples, f32_from_pcm16};

use super::{SPEECH_THRESHOLD, VoiceActivityDetector, VoiceActivityError};

/// 16-bit rounding noise alone is louder, so no live room falls below this.
const SILENCE_DB: f32 = -95.0;
/// Stands in for the room a noise gate hides. Whispering stands out from it, and faint hiss doesn't.
const GATED_ROOM_DB: f32 = -72.0;
/// Steady noise varies less than this, however loud. Whispered syllables vary more.
const VARIED_DB: f32 = 6.0;
const LEAST_DB: f32 = -65.0;
const ABOVE_QUIET_DB: f32 = 20.5;
const QUIET_PERCENT: usize = 5;
/// Holds a pause between words, yet lets a fan that starts mid-recording soon count as quiet.
const QUIET_WINDOW: Duration = Duration::from_secs(2);
/// A click is shorter than this.
const SUSTAINED: Duration = Duration::from_millis(96);
const RECENT: Duration = Duration::from_millis(2048);
/// Above this share, the sound is likely a breath or an "s" in normal speech. Calling it
/// whispering would hold back the last words.
const MOST_VOICED_PERCENT: usize = 35;
/// Normal speech rarely goes this long without voice, so later sound may be whispering.
const VOICE_GONE: Duration = Duration::from_secs(2);

/// Wraps a [`VoiceActivityDetector`] that listens for voices, so whispering,
/// which has no voice in it, also counts as speech.
///
/// Listens for high-pitched sound well above the recent quiet that `inner`
/// mostly misses. A noise that starts suddenly can match too.
pub struct UnvoicedVad<V> {
    inner: V,
    whispering: Option<Whispering>,
}

impl<V: VoiceActivityDetector> UnvoicedVad<V> {
    /// With `hears_whispers` off, scores exactly as `inner` does.
    pub fn new(inner: V, hears_whispers: bool) -> Self {
        Self {
            inner,
            whispering: (hears_whispers && V::FRAME_SAMPLES > 2)
                .then(|| Whispering::new(V::FRAME_SAMPLES)),
        }
    }
}

impl<V: VoiceActivityDetector> VoiceActivityDetector for UnvoicedVad<V> {
    const FRAME_SAMPLES: usize = V::FRAME_SAMPLES;

    fn reset(&mut self) {
        self.inner.reset();
        if let Some(whispering) = &mut self.whispering {
            whispering.reset();
        }
    }

    fn probability(&mut self, samples: &[i16]) -> Result<f32, VoiceActivityError> {
        let voiced = self.inner.probability(samples)?;
        if samples.len() != V::FRAME_SAMPLES {
            return Ok(voiced);
        }
        let whispered = self
            .whispering
            .as_mut()
            .is_some_and(|whispering| whispering.hears(samples, voiced >= SPEECH_THRESHOLD));
        Ok(if whispered && voiced < SPEECH_THRESHOLD {
            SPEECH_THRESHOLD
        } else {
            voiced
        })
    }
}

struct Whispering {
    loudness: Loudness,
    coverage: Coverage,
}

impl Whispering {
    fn new(frame_samples: usize) -> Self {
        let frames = |time| (canonical_samples(time) as usize / frame_samples).max(1);
        let sustained_frames = frames(SUSTAINED);
        Self {
            loudness: Loudness::new(sustained_frames, frames(QUIET_WINDOW)),
            coverage: Coverage::new(sustained_frames, frames(RECENT), frames(VOICE_GONE)),
        }
    }

    fn reset(&mut self) {
        self.loudness.reset();
        self.coverage.reset();
    }

    fn hears(&mut self, samples: &[i16], voiced: bool) -> bool {
        let stands_out = self.loudness.stands_out(high_pitched_db(samples));
        self.coverage.is_missing(voiced, stands_out)
    }
}

struct Loudness {
    sustained_frames: usize,
    quiet_frames: usize,
    /// `None` marks a frame a noise gate opened in.
    levels: VecDeque<Option<f32>>,
    scratch: Vec<f32>,
    gate_closed: bool,
}

impl Loudness {
    fn new(sustained_frames: usize, quiet_frames: usize) -> Self {
        Self {
            sustained_frames,
            quiet_frames,
            levels: VecDeque::with_capacity(quiet_frames),
            scratch: Vec::with_capacity(quiet_frames),
            gate_closed: false,
        }
    }

    fn reset(&mut self) {
        self.levels.clear();
        self.gate_closed = false;
    }

    fn stands_out(&mut self, level: f32) -> bool {
        if level < SILENCE_DB {
            // A gate may have closed partway through the previous frame.
            if !self.gate_closed {
                self.levels.pop_back();
            }
            self.gate_closed = true;
            return false;
        }
        // A gate may have opened partway through this frame, so its level is unreliable.
        let level = (!self.gate_closed).then_some(level);
        self.gate_closed = false;
        push_latest(&mut self.levels, level, self.quiet_frames);
        let sustained = self
            .levels
            .iter()
            .rev()
            .take(self.sustained_frames)
            .map(|level| level.unwrap_or(GATED_ROOM_DB))
            .fold(f32::INFINITY, f32::min);
        sustained > LEAST_DB
            && self
                .room()
                .is_some_and(|room| sustained - room >= ABOVE_QUIET_DB)
    }

    fn room(&mut self) -> Option<f32> {
        self.scratch.clear();
        self.scratch.extend(self.levels.iter().flatten());
        if self.varies() {
            self.scratch.resize(self.levels.len(), GATED_ROOM_DB);
        }
        let rank = self.scratch.len().checked_sub(1)? * QUIET_PERCENT / 100;
        let (_, room, _) = self.scratch.select_nth_unstable_by(rank, f32::total_cmp);
        Some(*room)
    }

    /// Leaves out the newest frame, since a gate may be closing in it.
    fn varies(&self) -> bool {
        let (quietest, loudest) = self
            .levels
            .iter()
            .rev()
            .skip(1)
            .flatten()
            .fold((f32::INFINITY, f32::NEG_INFINITY), |(low, high), &level| {
                (low.min(level), high.max(level))
            });
        loudest - quietest >= VARIED_DB
    }
}

struct Coverage {
    least_frames: usize,
    recent_frames: usize,
    voice_gone_frames: usize,
    /// Holds only whisper-like frames.
    called_speech: VecDeque<bool>,
    since_voice: usize,
}

impl Coverage {
    fn new(least_frames: usize, recent_frames: usize, voice_gone_frames: usize) -> Self {
        Self {
            least_frames,
            recent_frames,
            voice_gone_frames,
            called_speech: VecDeque::with_capacity(recent_frames),
            since_voice: 0,
        }
    }

    fn reset(&mut self) {
        self.called_speech.clear();
        self.since_voice = 0;
    }

    /// Needs every frame, whisper-like or not, to notice when the voice has gone.
    fn is_missing(&mut self, voiced: bool, whisper_like: bool) -> bool {
        self.since_voice = if voiced { 0 } else { self.since_voice + 1 };
        if self.since_voice == self.voice_gone_frames {
            self.called_speech.retain(|&speech| !speech);
        }
        if !whisper_like {
            return false;
        }
        push_latest(&mut self.called_speech, voiced, self.recent_frames);
        let frames = self.called_speech.len();
        let heard = self.called_speech.iter().filter(|&&speech| speech).count();
        frames >= self.least_frames && heard * 100 < MOST_VOICED_PERCENT * frames
    }
}

fn push_latest<T>(latest: &mut VecDeque<T>, value: T, most: usize) {
    if latest.len() == most {
        latest.pop_front();
    }
    latest.push_back(value);
}

/// Measures the second difference, which keeps fricatives and drops hum.
fn high_pitched_db(samples: &[i16]) -> f32 {
    let power: f32 = samples
        .windows(3)
        .map(|near| {
            let [first, middle, last] = [near[0], near[1], near[2]].map(f32_from_pcm16);
            (first - 2.0 * middle + last).powi(2)
        })
        .sum();
    10.0 * (power / (samples.len() - 2) as f32).log10()
}

#[cfg(test)]
mod tests {
    use super::super::LEAD_IN_FRAMES;
    use super::*;

    const FRAME: usize = 512;
    const SECOND: usize = 31;
    const ROOM: i16 = 7;
    const WHISPER: i16 = 1_300;

    struct Fixed(f32);

    impl VoiceActivityDetector for Fixed {
        const FRAME_SAMPLES: usize = FRAME;

        fn probability(&mut self, _: &[i16]) -> Result<f32, VoiceActivityError> {
            Ok(self.0)
        }
    }

    fn deaf() -> UnvoicedVad<Fixed> {
        UnvoicedVad::new(Fixed(0.0), true)
    }

    fn speech_frames(vad: &mut UnvoicedVad<Fixed>, amplitude: i16, frames: usize) -> usize {
        let hiss =
            std::array::from_fn::<_, FRAME, _>(
                |at| {
                    if at % 2 == 0 { amplitude } else { -amplitude }
                },
            );
        (0..frames)
            .filter(|_| vad.probability(&hiss).unwrap() >= SPEECH_THRESHOLD)
            .count()
    }

    #[test]
    fn whispering_opens_within_the_lead_in_and_ends_with_the_sound() {
        let mut vad = deaf();
        assert_eq!(speech_frames(&mut vad, ROOM, SECOND), 0);
        assert_eq!(speech_frames(&mut vad, WHISPER, LEAD_IN_FRAMES), 0);
        assert_eq!(speech_frames(&mut vad, WHISPER, 1), 1);
        assert_eq!(speech_frames(&mut vad, ROOM, SECOND), 0);
    }

    #[test]
    fn whispering_without_a_quiet_start_is_heard_once_it_first_dips() {
        let mut vad = deaf();
        let mut heard = 0;
        for _ in 0..30 {
            heard += speech_frames(&mut vad, WHISPER, 18);
            speech_frames(&mut vad, ROOM, 2);
        }
        assert!(heard > 30 * 18 * 3 / 4, "{heard} of 540 frames");
    }

    #[test]
    fn a_fan_that_starts_mid_recording_soon_counts_as_quiet() {
        let mut vad = deaf();
        speech_frames(&mut vad, ROOM, 3 * SECOND);
        assert!(speech_frames(&mut vad, WHISPER, 2 * SECOND) > 0);
        assert_eq!(speech_frames(&mut vad, WHISPER, 10 * SECOND), 0);
    }

    #[test]
    fn steady_noise_between_digital_silences_is_not_whispering() {
        // Neither length is a whole number of frames, so each cycle cuts a frame at another point.
        for noisy in [FRAME * 15 + 100, FRAME * 7 - 1] {
            let mut vad = deaf();
            let silent = FRAME * 20;
            let gated: Vec<i16> = (0..60 * FRAME * SECOND)
                .map(|at| match at % (silent + noisy) {
                    within if within < silent => 0,
                    within if within % 2 == 0 => WHISPER,
                    _ => -WHISPER,
                })
                .collect();
            for frame in gated.chunks_exact(FRAME) {
                assert_eq!(vad.probability(frame).unwrap(), 0.0, "{noisy} samples");
            }
        }
    }

    #[test]
    fn whispering_through_a_noise_gate_is_heard() {
        let mut vad = deaf();
        let mut heard = 0;
        for _ in 0..10 {
            speech_frames(&mut vad, 0, 10);
            for syllable in [WHISPER / 4, WHISPER, WHISPER / 4] {
                heard += speech_frames(&mut vad, syllable, 4);
            }
        }
        assert!(heard > 10 * 12 / 2, "{heard} of 120 frames");
    }

    #[test]
    fn a_click_is_not_whispering() {
        let mut vad = deaf();
        speech_frames(&mut vad, ROOM, SECOND);
        assert_eq!(speech_frames(&mut vad, 10_000, 1), 0);
        assert_eq!(speech_frames(&mut vad, ROOM, SECOND), 0);
    }

    #[test]
    fn a_hum_that_starts_mid_recording_is_not_whispering() {
        let mut vad = deaf();
        speech_frames(&mut vad, ROOM, SECOND);
        let hum: Vec<i16> = (0..FRAME * SECOND)
            .map(|at| {
                (3_000.0 * (at as f32 * std::f32::consts::TAU * 100.0 / 16_000.0).sin()) as i16
            })
            .collect();
        for frame in hum.chunks_exact(FRAME) {
            assert_eq!(vad.probability(frame).unwrap(), 0.0);
        }
    }

    #[test]
    fn a_breath_after_speech_the_detector_hears_does_not_extend_it() {
        let mut vad = deaf();
        speech_frames(&mut vad, ROOM, SECOND);
        vad.inner.0 = 1.0;
        speech_frames(&mut vad, WHISPER, 40);
        vad.inner.0 = 0.0;
        assert_eq!(speech_frames(&mut vad, WHISPER, 15), 0);
    }

    #[test]
    fn someone_who_starts_to_whisper_mid_recording_is_heard_within_two_seconds() {
        let mut vad = deaf();
        vad.inner.0 = 1.0;
        for _ in 0..10 {
            speech_frames(&mut vad, WHISPER, 18);
            speech_frames(&mut vad, ROOM, 2);
        }
        vad.inner.0 = 0.0;
        let heard = (0..2 * SECOND).step_by(12).any(|_| {
            let heard = speech_frames(&mut vad, WHISPER, 5) > 0;
            speech_frames(&mut vad, ROOM, 7);
            heard
        });
        assert!(heard);
    }

    #[test]
    fn a_reset_forgets_the_last_recording() {
        let mut vad = deaf();
        speech_frames(&mut vad, ROOM, SECOND);
        speech_frames(&mut vad, WHISPER, 5);
        vad.reset();
        assert_eq!(speech_frames(&mut vad, WHISPER, 3 * SECOND), 0);
    }

    #[test]
    fn frames_too_short_to_judge_score_as_the_inner_detector_does() {
        struct PerSample;
        impl VoiceActivityDetector for PerSample {
            const FRAME_SAMPLES: usize = 1;

            fn probability(&mut self, _: &[i16]) -> Result<f32, VoiceActivityError> {
                Ok(0.2)
            }
        }
        let mut per_sample = UnvoicedVad::new(PerSample, true);
        let mut per_frame = UnvoicedVad::new(Fixed(0.2), true);

        assert_eq!(per_sample.probability(&[WHISPER]).unwrap(), 0.2);
        assert_eq!(per_frame.probability(&[]).unwrap(), 0.2);
    }
}
