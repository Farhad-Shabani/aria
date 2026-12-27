use super::{HEARD_MARGIN_FRAMES, SILENCE_FLOOR, TRIM_FRAME_SAMPLES};
use crate::audio::adaptive_power_lift_with_noise;

/// A pause must run this many frames before a cut trusts it: about 416 ms,
/// longer than a stop closure.
pub(super) const TRIM_SILENCE_FRAMES: usize = 13;
/// A frame counts as quiet at or under this fraction of the buffer's loudest
/// frame. In a noisy room nothing falls under it and every trim becomes a
/// cap-forced cut.
const TRIM_QUIET_FRACTION: f32 = 0.05;
/// The margin over room noise a speech frame needs: 6 dB.
const SPEECH_OVER_NOISE: f32 = 4.0;
/// Frames in a row over a pause that break it from under the floor: about
/// 96 ms, longer than a key click.
const PAUSE_BREAK_FRAMES: usize = 3;
/// No frame this quiet is speech, however quiet the pause it follows:
/// -60 dBFS, under any distant voice and over a muted stream's dither.
const QUIETEST_SPEECH: f32 = 1e-6;
/// A lookback may open after a pause of this many frames without speech:
/// about 160 ms, longer than a stop closure inside a word.
const LOOKBACK_PAUSE_FRAMES: usize = 5;

/// Where a buffer's frames sit in the stream.
#[derive(Clone, Copy)]
pub(super) struct FrameGrid {
    opening: u64,
}

impl FrameGrid {
    pub(super) fn new(opening: u64) -> Self {
        Self { opening }
    }

    /// The frame that holds `at`. A position before the opening falls in
    /// the first frame.
    pub(super) fn index(self, at: u64) -> usize {
        at.saturating_sub(self.opening) as usize / TRIM_FRAME_SAMPLES
    }

    /// The first frame that starts at or after `at`.
    pub(super) fn past(self, at: u64) -> usize {
        at.saturating_sub(self.opening)
            .div_ceil(TRIM_FRAME_SAMPLES as u64) as usize
    }

    pub(super) fn start(self, frame: usize) -> u64 {
        self.opening + (frame * TRIM_FRAME_SAMPLES) as u64
    }
}

pub(super) struct Pause {
    /// Where to cut, as a sample offset into the buffer.
    pub(super) at: usize,
    /// The loudest frame's mean square past the cut, where the next buffer
    /// opens. The last word's fade before it doesn't count.
    pub(super) level: f32,
}

/// A buffer's loudness, frame by frame, and the levels that split it into
/// quiet and speech.
pub(super) struct Loudness {
    pub(super) squares: Vec<f32>,
    pub(super) loudest: f32,
    pub(super) floor: f32,
    quiet: f32,
    quietest: f32,
    /// A soft sentence after one loud word is quiet beside that word, yet
    /// still speech.
    speech: f32,
}

impl Loudness {
    #[cfg(test)]
    pub(super) fn of(buffer: &[f32]) -> Self {
        Self::of_with_peak(buffer, &mut 0.0)
    }

    pub(super) fn of_with_peak(buffer: &[f32], press_peak: &mut f32) -> Self {
        let squares: Vec<f32> = buffer
            .chunks(TRIM_FRAME_SAMPLES)
            .filter(|frame| frame.len() == TRIM_FRAME_SAMPLES)
            .map(|frame| {
                frame.iter().map(|sample| sample * sample).sum::<f32>() / TRIM_FRAME_SAMPLES as f32
            })
            .collect();
        let loudest = squares.iter().copied().fold(0.0_f32, f32::max);
        let quiet = loudest * TRIM_QUIET_FRACTION;
        let (lift, noise) = adaptive_power_lift_with_noise(&squares, press_peak);
        let floor = SILENCE_FLOOR / lift;
        let quietest = QUIETEST_SPEECH / lift;
        // Capped at `quiet` above `quietest` so loud speech counts as
        // speech while dither never does.
        let speech = (noise * SPEECH_OVER_NOISE)
            .max(floor)
            .min(quiet)
            .max(quietest);
        Self {
            squares,
            loudest,
            floor,
            quiet,
            quietest,
            speech,
        }
    }

    /// How many whole frames the buffer holds.
    pub(super) fn frames(&self) -> usize {
        self.squares.len()
    }

    pub(super) fn is_loud(&self, frame: usize) -> bool {
        self.squares[frame] > self.quiet
    }

    pub(super) fn is_speech(&self, frame: usize) -> bool {
        self.squares[frame] > self.speech
    }

    /// Where the buffer's speech begins, as a sample offset into it: the
    /// first run of speech frames too long to be a click.
    pub(super) fn speech_start(&self) -> Option<usize> {
        let mut run = 0;
        for frame in 0..self.frames() {
            run = if self.is_speech(frame) { run + 1 } else { 0 };
            if run == PAUSE_BREAK_FRAMES {
                return Some((frame + 1 - run) * TRIM_FRAME_SAMPLES);
            }
        }
        None
    }

    /// The first sample of the frame that breaks the opening pause. A run
    /// above the room noise also counts when a distant voice stays below
    /// the ordinary speech floor.
    pub(super) fn end_of_pause(&self, level: f32) -> Option<usize> {
        let ceiling = (level * SPEECH_OVER_NOISE).clamp(self.quietest, self.floor);
        let mut run = 0;
        for (frame, &power) in self.squares.iter().enumerate() {
            if power > ceiling {
                run += 1;
                if power > self.floor || run == PAUSE_BREAK_FRAMES {
                    return Some((frame + 1 - run) * TRIM_FRAME_SAMPLES);
                }
            } else {
                run = 0;
            }
        }
        None
    }

    /// Where the last pause in `audio` gives way to speech, as a sample
    /// offset into it. The buffer's speech level judges `audio`, so it must
    /// come from the same room.
    pub(super) fn last_pause_end(&self, audio: &[f32]) -> Option<usize> {
        let speech: Vec<bool> = audio
            .chunks_exact(TRIM_FRAME_SAMPLES)
            .map(|frame| {
                let square =
                    frame.iter().map(|sample| sample * sample).sum::<f32>() / frame.len() as f32;
                square > self.speech
            })
            .collect();
        let mut end = speech.len();
        while let Some(sound) = speech[..end].iter().rposition(|&speech| speech) {
            let quiet = speech[..sound]
                .iter()
                .rev()
                .take_while(|&&speech| !speech)
                .count();
            let pause = sound - quiet;
            if quiet >= LOOKBACK_PAUSE_FRAMES {
                return Some(sound * TRIM_FRAME_SAMPLES);
            }
            end = pause;
        }
        None
    }

    /// Where the buffer's tail opens onto a real pause, as a sample offset
    /// into the buffer. Only a pause the buffer ends in qualifies: a quiet
    /// run followed by more speech is a dip inside a sentence, and cutting
    /// there would keep audio whose words were already delivered, which the
    /// next buffer would deliver again.
    pub(super) fn trailing_pause(&self) -> Option<Pause> {
        let quiet = (0..self.squares.len())
            .rev()
            .take_while(|&frame| !self.is_loud(frame))
            .count();
        if quiet < TRIM_SILENCE_FRAMES {
            return None;
        }
        let start = self.squares.len() - quiet;
        Some(self.pause_in(start..self.squares.len()))
    }

    /// The pause after a word timed over frames `word`. It opens right
    /// after speech, inside the timing or within `HEARD_MARGIN_FRAMES` past
    /// it, and stays free of speech long enough to trust before `until`.
    ///
    /// The word must sound before the pause, though its timing may be off
    /// at either end. An early start leaves only a neighbour's last frames
    /// before the pause, with the word after it. A late end runs past the
    /// pause into the next words. So the pause counts when the rest of the
    /// timing is quiet, or when more speech precedes it than a neighbour
    /// leaves.
    ///
    /// Quiet beside the loudest frame is not enough here. A soft word after
    /// a loud one reads as quiet, and a cut there splits it.
    pub(super) fn pause_after(&self, word: std::ops::Range<usize>, until: usize) -> Option<Pause> {
        let until = until.min(self.squares.len());
        let quiet_from = |start: usize| {
            (start..until)
                .take_while(|&frame| !self.is_speech(frame))
                .count()
        };
        let opens = word.start + 1..word.end + HEARD_MARGIN_FRAMES;
        let start = opens.take_while(|&frame| frame < until).find(|&frame| {
            let quiet = quiet_from(frame);
            let sound = (word.start..frame)
                .rev()
                .take_while(|&frame| self.is_speech(frame))
                .count();
            let rest_is_quiet = frame + quiet >= word.end.min(until);
            quiet >= TRIM_SILENCE_FRAMES
                && sound > 0
                && (rest_is_quiet || sound > HEARD_MARGIN_FRAMES)
        })?;
        Some(self.pause_in(start..start + quiet_from(start)))
    }

    pub(super) fn has_pause_after(&self, word: std::ops::Range<usize>) -> bool {
        let until = self.squares.len();
        let end = word.end.min(until);
        let Some(last_sound) = (word.start..end).rfind(|&frame| self.is_speech(frame)) else {
            return self.trailing_pause().is_some();
        };
        let mut start = last_sound + 1;
        let limit = (word.end + HEARD_MARGIN_FRAMES).min(until);
        while start < limit && self.is_speech(start) {
            start += 1;
        }
        let quiet = (start..until)
            .take_while(|&frame| !self.is_speech(frame))
            .count();
        quiet >= TRIM_SILENCE_FRAMES
    }

    fn pause_in(&self, quiet: std::ops::Range<usize>) -> Pause {
        let at = quiet.start + quiet.len() / 2;
        Pause {
            at: at * TRIM_FRAME_SAMPLES,
            level: self.squares[at..quiet.end]
                .iter()
                .copied()
                .fold(0.0_f32, f32::max),
        }
    }
}
