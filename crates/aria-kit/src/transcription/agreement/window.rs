use std::time::Duration;

use super::BufferPause;
use super::loudness::Loudness;
use crate::audio::canonical_samples;
use crate::transcription::Horizon;

/// The least audio before a cut that is decoded again with the buffer.
/// Alone, a buffer always opens a new sentence.
pub(super) const LOOKBACK_MIN_SAMPLES: u64 = canonical_samples(Duration::from_secs(3));
pub(super) const LOOKBACK_MAX_SAMPLES: u64 = canonical_samples(Duration::from_secs(6));
/// How much quiet a lead-in after a cut holds. Measured against 300 and
/// 400 ms, it leaves the fewest empty decodes.
pub(super) const LEAD_IN_SAMPLES: u64 = canonical_samples(Duration::from_millis(200));
/// The closing pad: silence before the closing decode of a model that opens
/// on a lead-in. Measured on Parakeet against no pad.
pub(super) const CLOSING_PAD_SAMPLES: u64 = canonical_samples(Duration::from_secs(1));

/// Where a model needs the windows agreement hands it to open.
///
/// To choose, decode windows of one recording that open inside a word, and
/// count those that return no words. A model that returns words for nearly
/// all of them decodes a window anywhere. A lead-in is no safe default: such
/// a model may lose or repeat words on a lead-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowOpening {
    Anywhere,
    /// The model needs a window to open as an utterance does, on a lead-in:
    /// 100 to 400 ms of quiet, then speech. Handed a window that opens
    /// inside speech, it often returns no words for that speech.
    ///
    /// Agreement then opens a lookback on the lead-in after an earlier
    /// pause, where one is in reach. A buffer cut in a pause opens on the
    /// lead-in to its own speech only where a [`Horizon`] bounds the pull.
    /// A stream's closing decode, which releases its unconfirmed words,
    /// opens on the closing pad.
    OnLeadIn {
        /// How early the first word can end relative to the start of real audio.
        /// With `Duration::ZERO`, the word must end after the padding.
        first_word_tolerance: Duration,
    },
}

impl WindowOpening {
    pub(super) fn longest_lookback(self) -> u64 {
        match self {
            Self::Anywhere => LOOKBACK_MIN_SAMPLES,
            Self::OnLeadIn { .. } => LOOKBACK_MAX_SAMPLES,
        }
    }

    /// A sample offset into `before`, the audio in a lookback's reach up to
    /// the cut.
    pub(super) fn lookback_in(self, before: &[f32], loudness: &Loudness) -> usize {
        let least = before.len().saturating_sub(LOOKBACK_MIN_SAMPLES as usize);
        match self {
            Self::Anywhere => least,
            Self::OnLeadIn { .. } => loudness
                .last_pause_end(&before[..least])
                .map_or(least, lead_in_before),
        }
    }

    /// Where a decode of the buffer alone opens, as a sample offset into
    /// it. Each decode finds the speech again, so the opening moves past a
    /// breath once words follow it.
    ///
    /// Only a pull within a horizon opens on a lead-in: its caller stops
    /// the decodes where the speech pauses. An unbounded pull decodes on
    /// through a pause. There the model guesses a word past the last one
    /// spoken, and two decodes agree on it.
    pub(super) fn buffer_in(
        self,
        pause: BufferPause,
        horizon: Horizon,
        loudness: &Loudness,
    ) -> usize {
        let leads_in = matches!(self, Self::OnLeadIn { .. })
            && matches!(pause, BufferPause::BrokenAt(_))
            && horizon != Horizon::Unbounded;
        let speech = loudness.speech_start().filter(|_| leads_in);
        speech.map_or(0, lead_in_before)
    }

    /// The closing pad for this opening. No later decode checks the closing
    /// decode's words. A model that opens on a lead-in, given little quiet
    /// before its speech, adds a word past the last one spoken. The pad is
    /// silence, not earlier audio, which may hold sound the model would name.
    pub(super) fn closing_pad(self) -> usize {
        match self {
            Self::OnLeadIn { .. } => CLOSING_PAD_SAMPLES as usize,
            Self::Anywhere => 0,
        }
    }

    pub(super) fn first_word_tolerance(self) -> Duration {
        match self {
            Self::OnLeadIn {
                first_word_tolerance,
            } => first_word_tolerance,
            Self::Anywhere => Duration::ZERO,
        }
    }
}

fn lead_in_before(speech: usize) -> usize {
    speech.saturating_sub(LEAD_IN_SAMPLES as usize)
}
