//! Speech the recognizer skipped: sound that passes for speech in frames
//! no heard word covers.

use std::ops::Range;

use super::loudness::{FrameGrid, Loudness};
use super::{HEARD_MARGIN_FRAMES, Word};

/// Speech frames in a row that no word covers before the buffer counts as
/// skipped speech: about half a second, longer than a cough or a breath.
const UNHEARD_SPEECH_FRAMES: usize = 17;

/// Sample span of the first stretch of speech no heard word accounts for,
/// from the frame that holds `from` on. An untimed word leaves no speech
/// skipped.
///
/// Before the last heard word, only loud frames count. The model skipped
/// past softer sound there to reach that word, so it is background. Past
/// the last heard word, soft sound may be words the model has not caught
/// yet.
///
/// No frame counts from the one that holds `reheard` to the next heard
/// word: a buffer cut to hear that stretch again left it unnamed.
pub(super) fn unheard_speech(
    loudness: &Loudness,
    frames: FrameGrid,
    words: &[Word],
    from: u64,
    reheard: Option<u64>,
) -> Option<Range<u64>> {
    let heard = heard_frames(words, frames, loudness.frames())?;
    let past_last_word = heard
        .iter()
        .rposition(|&heard| heard)
        .map_or(0, |last| last + 1);
    let mut unheard: Vec<bool> = (0..heard.len())
        .map(|frame| {
            let sounds = if frame < past_last_word {
                loudness.is_loud(frame)
            } else {
                loudness.is_speech(frame)
            };
            sounds && !heard[frame]
        })
        .collect();
    if let Some(at) = reheard.map(|at| frames.index(at).min(heard.len())) {
        let next_word = heard[at..].iter().position(|&heard| heard);
        unheard[at..next_word.map_or(heard.len(), |word| at + word)].fill(false);
    }
    first_run(
        frames.index(from)..unheard.len(),
        UNHEARD_SPEECH_FRAMES,
        |frame| unheard[frame],
    )
    .map(|run| frames.start(run.start)..frames.start(run.end))
}

/// Which of the buffer's `count` frames a word covers, reaching as far as
/// its timing may be off. `None` when a word is untimed.
fn heard_frames(words: &[Word], frames: FrameGrid, count: usize) -> Option<Vec<bool>> {
    let mut heard = vec![false; count];
    for word in words {
        let span = word.span.as_ref()?;
        let first = frames.index(span.start).saturating_sub(HEARD_MARGIN_FRAMES);
        let last = (frames.index(span.end) + HEARD_MARGIN_FRAMES).min(count);
        heard[first.min(last)..last].fill(true);
    }
    Some(heard)
}

fn first_run(
    frames: Range<usize>,
    length: usize,
    holds: impl Fn(usize) -> bool,
) -> Option<Range<usize>> {
    let mut run = 0;
    let end = frames.end;
    for frame in frames {
        run = if holds(frame) { run + 1 } else { 0 };
        if run == length {
            let start = frame + 1 - length;
            let mut stop = frame + 1;
            while stop < end && holds(stop) {
                stop += 1;
            }
            return Some(start..stop);
        }
    }
    None
}
