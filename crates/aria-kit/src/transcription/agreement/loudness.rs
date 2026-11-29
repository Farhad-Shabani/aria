use super::{HEARD_MARGIN_FRAMES, SILENCE_FLOOR, TRIM_FRAME_SAMPLES, Word};

/// A pause must run this many frames before a cut trusts it: about 416 ms,
/// longer than a stop closure.
const TRIM_SILENCE_FRAMES: usize = 13;
/// A frame counts as quiet at or under this fraction of the buffer's loudest
/// frame. In a noisy room nothing falls under it and every trim becomes a
/// cap-forced cut.
const TRIM_QUIET_FRACTION: f32 = 0.05;
/// Speech frames in a row that no word covers before the buffer counts as
/// skipped speech: about half a second, longer than a cough or a breath.
const UNHEARD_SPEECH_FRAMES: usize = 16;
/// A buffer's quietest tenth of frames is its room noise. The single
/// quietest frame could be a dropout.
const NOISE_FRAME_DIVISOR: usize = 10;
/// The margin over room noise a speech frame needs: 6 dB.
const SPEECH_OVER_NOISE: f32 = 4.0;
/// Frames in a row over a pause that break it from under the floor: about
/// 96 ms, longer than a key click.
const PAUSE_BREAK_FRAMES: usize = 3;
/// No frame this quiet is speech, however quiet the pause it follows:
/// -60 dBFS, under any distant voice and over a muted stream's dither.
const QUIETEST_SPEECH: f32 = 1e-6;

fn room_noise(squares: &[f32]) -> f32 {
    if squares.is_empty() {
        return 0.0;
    }
    let mut powers = squares.to_vec();
    let rank = powers.len() / NOISE_FRAME_DIVISOR;
    let (_, noise, _) = powers.select_nth_unstable_by(rank, f32::total_cmp);
    *noise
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
    quiet: f32,
    /// A soft sentence after one loud word is quiet beside that word, yet
    /// still speech.
    speech: f32,
}

impl Loudness {
    pub(super) fn of(buffer: &[f32]) -> Self {
        let squares: Vec<f32> = buffer
            .chunks(TRIM_FRAME_SAMPLES)
            .filter(|frame| frame.len() == TRIM_FRAME_SAMPLES)
            .map(|frame| {
                frame.iter().map(|sample| sample * sample).sum::<f32>() / TRIM_FRAME_SAMPLES as f32
            })
            .collect();
        let loudest = squares.iter().copied().fold(0.0_f32, f32::max);
        let quiet = loudest * TRIM_QUIET_FRACTION;
        // Capped at `quiet`, so every loud frame is also speech.
        let speech = (room_noise(&squares) * SPEECH_OVER_NOISE)
            .max(SILENCE_FLOOR)
            .min(quiet);
        Self {
            squares,
            loudest,
            quiet,
            speech,
        }
    }

    fn is_loud(&self, frame: usize) -> bool {
        self.squares[frame] > self.quiet
    }

    fn is_speech(&self, frame: usize) -> bool {
        self.squares[frame] > self.speech
    }

    /// The first sample of the frame that breaks the opening pause. A run
    /// above the room noise also counts when a distant voice stays below
    /// the ordinary speech floor.
    pub(super) fn end_of_pause(&self, level: f32) -> Option<usize> {
        let ceiling = (level * SPEECH_OVER_NOISE).clamp(QUIETEST_SPEECH, SILENCE_FLOOR);
        let mut run = 0;
        for (frame, &power) in self.squares.iter().enumerate() {
            if power > ceiling {
                run += 1;
                if power > SILENCE_FLOOR || run == PAUSE_BREAK_FRAMES {
                    return Some((frame + 1 - run) * TRIM_FRAME_SAMPLES);
                }
            } else {
                run = 0;
            }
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

    /// Where speech no heard word accounts for begins, at or after `from`:
    /// the first of enough speech frames in a row outside every word's
    /// timing. Untimed words vouch for the whole buffer.
    ///
    /// Before the last heard word, only loud frames count. The model skipped
    /// past softer sound there to reach that word, so it is background. Past
    /// the last heard word, soft sound may be words the model has not caught
    /// yet.
    pub(super) fn unheard_speech(
        &self,
        buffer_start: u64,
        words: &[Word],
        from: u64,
    ) -> Option<u64> {
        let frame =
            |position: u64| position.saturating_sub(buffer_start) as usize / TRIM_FRAME_SAMPLES;
        let mut heard = vec![false; self.squares.len()];
        for word in words {
            let span = word.span.as_ref()?;
            let first = frame(span.start).saturating_sub(HEARD_MARGIN_FRAMES);
            let last = (frame(span.end) + HEARD_MARGIN_FRAMES).min(heard.len());
            heard[first.min(last)..last].fill(true);
        }
        let past_last_word = heard
            .iter()
            .rposition(|&heard| heard)
            .map_or(0, |last| last + 1);
        let mut run = 0;
        for (index, &heard) in heard.iter().enumerate().skip(frame(from)) {
            let speech = if index < past_last_word {
                self.is_loud(index)
            } else {
                self.is_speech(index)
            };
            run = if speech && !heard { run + 1 } else { 0 };
            if run > UNHEARD_SPEECH_FRAMES {
                let first = index + 1 - run;
                return Some(buffer_start + (first * TRIM_FRAME_SAMPLES) as u64);
            }
        }
        None
    }
}
