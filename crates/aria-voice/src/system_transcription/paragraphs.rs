//! Where a system transcription's paragraphs break, kept apart from the file
//! that writes them.

use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::transcription::{ends_sentence, without_closing_mark};

use super::event::ParagraphJoin;
use crate::speaker::Label;

/// A pause this long always starts a new paragraph.
pub const GAP_BREAK: Duration = Duration::from_secs(3);
/// After a sentence ends, even a short pause starts one. Such a pause
/// often lands near a speaker change.
const SENTENCE_GAP: Duration = Duration::from_secs(1);
/// Gapless audio (music, back-to-back talk) still breaks: at the first
/// sentence end past this size.
const FULL_PARAGRAPH_CHARS: usize = 400;
/// Text nothing punctuates breaks here, mid-sentence.
const MAX_PARAGRAPH_CHARS: usize = 3 * FULL_PARAGRAPH_CHARS;

/// One decoded segment, as the paragraph rules read it.
#[derive(Debug, Clone)]
pub(super) struct Segment {
    pub(super) text: String,
    /// Seconds into the recording.
    pub(super) at: u64,
    pub(super) span: Option<Range<u64>>,
    /// How long after the previous segment this one arrived. The pause, when
    /// either of them is untimed.
    pub(super) arrived_after: Duration,
    /// How the decode that delivered it read the boundary before it.
    pub(super) sentence_ended_before: Option<bool>,
    pub(super) embedding: Option<Vec<f32>>,
}

impl Segment {
    /// Where its audio ends in the recording, or where it began when nobody
    /// timed its words.
    pub(super) fn ended_at(&self) -> u64 {
        self.span.as_ref().map_or_else(
            || canonical_samples(Duration::from_secs(self.at)),
            |span| span.end,
        )
    }

    /// Whether it follows `previous` closely enough to be one utterance.
    pub(super) fn follows(&self, previous: &Self) -> bool {
        let ended = canonical_duration(previous.ended_at()).as_secs();
        self.at.saturating_sub(ended) < GAP_BREAK.as_secs()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Paragraph {
    /// Seconds into the recording at its first segment.
    pub(super) at: u64,
    /// Seconds into the recording where its audio ended.
    pub(super) ended: u64,
    pub(super) label: Option<Label>,
    /// A pause or the size cap opened it, so a rewrite keeps it apart from
    /// the one before. A label change or a rewrite's own flush did not.
    pub(super) after_break: bool,
    pub(super) text: String,
    /// Sum of its segments' embeddings.
    embedding: Vec<f32>,
}

impl Paragraph {
    /// Unit-norm. `None` when no segment in it carried an embedding.
    pub(super) fn embedding(&self) -> Option<Vec<f32>> {
        crate::speaker::normalized(self.embedding.clone())
    }

    fn add_embedding(&mut self, embedding: &[f32]) {
        if self.embedding.is_empty() {
            self.embedding.resize(embedding.len(), 0.0);
        }
        for (sum, value) in self.embedding.iter_mut().zip(embedding) {
            *sum += value;
        }
    }
}

/// The paragraphs `history` makes under `labels`, one for each. A missing
/// label takes a neighbour's, and neighbours left with one label and no real
/// pause between them read as one.
pub(super) fn relabeled(history: &[Paragraph], mut labels: Vec<Option<Label>>) -> Vec<Paragraph> {
    crate::speaker::settle(&mut labels, |index| {
        history
            .get(index + 1)
            .is_some_and(|next| next.at.saturating_sub(history[index].ended) < GAP_BREAK.as_secs())
    });
    labels.resize(history.len(), None);
    let mut relabeled: Vec<Paragraph> = Vec::new();
    for (paragraph, label) in history.iter().zip(labels) {
        match relabeled.last_mut() {
            Some(last)
                if last.label == label
                    && !paragraph.after_break
                    && paragraph.at.saturating_sub(last.ended) <= 1 =>
            {
                last.text.push(' ');
                last.text.push_str(&paragraph.text);
                last.ended = paragraph.ended;
                last.add_embedding(&paragraph.embedding);
            }
            _ => relabeled.push(Paragraph {
                label,
                ..paragraph.clone()
            }),
        }
    }
    relabeled
}

#[derive(Debug, Clone, Default)]
pub(super) struct Paragraphs {
    closed: Vec<Paragraph>,
    open: Option<Paragraph>,
    /// Where the latest segment's words ended in the recording. `None` when
    /// nobody timed it.
    last_heard_to: Option<u64>,
}

impl Paragraphs {
    pub(super) fn closed(&self) -> &[Paragraph] {
        &self.closed
    }

    pub(super) fn into_closed(self) -> Vec<Paragraph> {
        self.closed
    }

    /// Every paragraph in order, the open one last.
    pub(super) fn all(&self) -> impl Iterator<Item = &Paragraph> {
        self.closed.iter().chain(&self.open)
    }

    pub(super) fn close(&mut self) {
        self.closed.extend(self.open.take());
    }

    pub(super) fn add(&mut self, segment: &Segment, label: Option<&Label>) -> ParagraphJoin {
        // The pause is read off the recording. Arrivals also wait on the
        // decoder, which says nothing of the speaker. Unless both segments
        // were timed, only their arrivals are known.
        let pause = match (self.last_heard_to, &segment.span) {
            (Some(heard_to), Some(span)) => canonical_duration(span.start.saturating_sub(heard_to)),
            _ => segment.arrived_after,
        };
        let open_text = self.open.as_ref().map_or("", |open| open.text.as_str());
        let speaker_changed = self
            .open
            .as_ref()
            .is_some_and(|open| open.label.as_ref() != label);
        let breaks = breaks_before(pause, open_text, segment.sentence_ended_before);
        if speaker_changed || breaks {
            self.close();
        }
        let starts_paragraph = self.open.is_none();
        let paragraph = self.open.get_or_insert_with(|| Paragraph {
            at: segment.at,
            ended: segment.at,
            label: label.cloned(),
            after_break: breaks,
            text: String::new(),
            embedding: Vec::new(),
        });
        // The decoder takes back only a mark its own rule reads as closing,
        // so the dot of "U.S." stays.
        let kept = without_closing_mark(&paragraph.text).len();
        let takes_back_closing_mark = !starts_paragraph
            && segment.sentence_ended_before == Some(false)
            && kept < paragraph.text.len();
        if takes_back_closing_mark {
            paragraph.text.truncate(kept);
        }
        if !starts_paragraph {
            paragraph.text.push(' ');
        }
        paragraph.text.push_str(segment.text.trim());
        // Where the paragraph's audio ends, not where its last segment began.
        // Both the settle rule and the coalescing in a rewrite measure the
        // gap to the next paragraph from here, and a start reads as a longer
        // pause than there was.
        paragraph.ended = canonical_duration(segment.ended_at())
            .as_secs()
            .max(segment.at);
        if let Some(embedding) = &segment.embedding {
            paragraph.add_embedding(embedding);
        }
        self.last_heard_to = segment.span.as_ref().map(|span| span.end);
        if starts_paragraph {
            ParagraphJoin::Starts
        } else if takes_back_closing_mark {
            ParagraphJoin::TakesBackClosingMark
        } else {
            ParagraphJoin::Continues
        }
    }
}

/// Whether an arriving segment closes the open paragraph, after `pause`.
///
/// A closing mark ends a sentence only while the segment's decode agrees:
/// a decode writes one at its window's end, and the next takes it back when
/// the speaker goes on.
fn breaks_before(pause: Duration, paragraph: &str, sentence_ended_before: Option<bool>) -> bool {
    if paragraph.is_empty() {
        return false;
    }
    if paragraph.len() >= MAX_PARAGRAPH_CHARS || pause >= GAP_BREAK {
        return true;
    }
    let sentence_ended = ends_sentence(paragraph) && sentence_ended_before != Some(false);
    sentence_ended && (pause >= SENTENCE_GAP || paragraph.len() >= FULL_PARAGRAPH_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_break_on_pauses_sentence_ends_and_the_size_cap() {
        let full = "x".repeat(FULL_PARAGRAPH_CHARS);
        let cases = [
            ("", Duration::from_secs(60), false),
            ("mid sentence words", Duration::from_secs(1), false),
            ("mid sentence words", GAP_BREAK, true),
            ("a finished sentence.", SENTENCE_GAP, true),
            ("a finished sentence.", Duration::from_millis(200), false),
            ("shouted!", SENTENCE_GAP, true),
            // A full paragraph waits for its sentence to end.
            (full.as_str(), Duration::ZERO, false),
        ];
        for (paragraph, pause, expected) in cases {
            assert_eq!(
                breaks_before(pause, paragraph, None),
                expected,
                "{paragraph:?} after {pause:?}"
            );
        }
        assert!(breaks_before(Duration::ZERO, &format!("{full}."), None));
        assert!(breaks_before(
            Duration::ZERO,
            &"x".repeat(MAX_PARAGRAPH_CHARS),
            None
        ));
    }
}
