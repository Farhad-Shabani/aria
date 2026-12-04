//! Where a decode window opens for a given model.

use std::time::Duration;

use super::BufferPause;
use super::loudness::Loudness;
use crate::audio::canonical_samples;
use crate::transcription::Horizon;

/// The least audio before a cut that is decoded again with the buffer.
/// Alone, a buffer always opens a new sentence.
pub(super) const LOOKBACK_MIN_SAMPLES: u64 = canonical_samples(Duration::from_secs(3));
/// The most, for a lookback that reaches back to a lead-in.
pub(super) const LOOKBACK_MAX_SAMPLES: u64 = canonical_samples(Duration::from_secs(6));
/// How much quiet a lead-in after a cut holds. Measured against 300 and
/// 400 ms, it leaves the fewest empty decodes.
pub(super) const LEAD_IN_SAMPLES: u64 = canonical_samples(Duration::from_millis(200));

/// What a model needs of where its windows open.
///
/// Agreement picks where each window it hands
/// [`Recognizer::recognize_with`] begins.
///
/// To choose, decode windows of one recording that open inside a word, and
/// count those that return no words. A model that returns words for nearly
/// all of them decodes a window anywhere. A lead-in is no safe default: such
/// a model may lose or repeat words on one.
///
/// [`Recognizer::recognize_with`]: crate::transcription::Recognizer::recognize_with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowOpening {
    /// The model decodes a window wherever it opens: inside a word, or deep
    /// in a pause.
    Anywhere,
    /// The model needs a window to open as an utterance does, on a lead-in:
    /// 100 to 400 ms of quiet, then speech. Handed a window that opens
    /// inside speech, it often returns no words for that speech. After a
    /// longer quiet it does so less often, and still more than after a
    /// lead-in.
    ///
    /// Agreement then opens a lookback on the lead-in after an earlier
    /// pause, where one is in reach. A buffer cut in a pause opens on the
    /// lead-in to its own speech only where a [`Horizon`] bounds the pull.
    OnLeadIn,
}

impl WindowOpening {
    pub(super) fn longest_lookback(self) -> u64 {
        match self {
            Self::Anywhere => LOOKBACK_MIN_SAMPLES,
            Self::OnLeadIn => LOOKBACK_MAX_SAMPLES,
        }
    }

    /// Where a lookback opens, as a sample offset into `before`, the audio
    /// in its reach up to the cut: [`LOOKBACK_MIN_SAMPLES`] before the cut,
    /// or on the lead-in after the last pause before that.
    pub(super) fn lookback_in(self, before: &[f32], loudness: &Loudness) -> usize {
        let least = before.len().saturating_sub(LOOKBACK_MIN_SAMPLES as usize);
        match self {
            Self::Anywhere => least,
            Self::OnLeadIn => loudness
                .last_pause_end(&before[..least])
                .map_or(least, lead_in_before),
        }
    }

    /// Where a decode of the buffer alone opens, as a sample offset into
    /// it: at the cut, or on the lead-in to the buffer's speech once sound
    /// has broken the pause it was cut in. The speech is found again each
    /// decode, so the opening moves on from a breath once words follow it.
    ///
    /// Only a pull within a horizon opens on a lead-in: its caller stops
    /// the decodes where the speech pauses. An unbounded pull decodes on
    /// through a pause, where two decodes agree on a word the model guessed
    /// past the last one spoken.
    pub(super) fn buffer_in(
        self,
        pause: BufferPause,
        horizon: Horizon,
        loudness: &Loudness,
    ) -> usize {
        let leads_in = self == Self::OnLeadIn
            && matches!(pause, BufferPause::BrokenAt(_))
            && horizon != Horizon::Unbounded;
        let speech = loudness.speech_start().filter(|_| leads_in);
        speech.map_or(0, lead_in_before)
    }
}

fn lead_in_before(speech: usize) -> usize {
    speech.saturating_sub(LEAD_IN_SAMPLES as usize)
}
