use std::time::Duration;

use aria_kit::audio::canonical_duration;

use super::event::StopReason;
use super::paragraphs::Paragraph;
use super::side::Side;
use crate::speaker::Label;

/// What a session that didn't fail wrote.
#[derive(Debug)]
pub struct Transcribed {
    pub reason: StopReason,
    pub lines: Vec<HeardLine>,
    /// Too little speech was under some words to trust them, so `lines` lacks
    /// them.
    pub has_dropped_words: bool,
    /// Decodes disagreed about some words to the end, so `lines` lacks them.
    pub has_disputed_words: bool,
}

impl Transcribed {
    /// Whether `lines` lacks words, which only a final pass can judge.
    pub fn left_out_words(&self) -> bool {
        self.has_dropped_words || self.has_disputed_words
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeardLine {
    pub(super) side: Side,
    pub(super) from: Duration,
    pub(super) to: Duration,
    pub(super) label: Option<Label>,
    pub(super) text: String,
    /// Whether `from` and `to` are where its words are, and not the bounds of
    /// the audio it was decoded from.
    pub(super) is_timed: bool,
    /// Whether the saved audio has all of it.
    pub(super) has_audio: bool,
    /// Kept from the live transcript, because the saved audio lacks it.
    pub(super) is_live: bool,
}

impl HeardLine {
    #[cfg(any(test, feature = "test-util"))]
    pub fn for_tests(side: Side, from: Duration, text: &str) -> Self {
        Self {
            side,
            from,
            to: from + Duration::from_secs(1),
            label: None,
            text: text.to_owned(),
            is_timed: true,
            has_audio: true,
            is_live: false,
        }
    }
}

impl From<&Paragraph> for HeardLine {
    fn from(paragraph: &Paragraph) -> Self {
        Self {
            side: paragraph.side,
            from: canonical_duration(paragraph.span.start),
            to: canonical_duration(paragraph.span.end),
            label: paragraph.label.clone(),
            text: paragraph.text.clone(),
            is_timed: paragraph.is_timed,
            has_audio: true,
            is_live: false,
        }
    }
}
