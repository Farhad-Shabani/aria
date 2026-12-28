//! How a system transcription's segments group into paragraphs.

use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::transcription::SentenceBoundary;

use super::event::ParagraphJoin;
use super::side::Side;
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
    pub(super) side: Side,
    /// Whose voice it is. Only segments on your side have it.
    pub(super) label: Option<Label>,
    pub(super) text: String,
    /// Where the audio it was decoded from starts, in samples.
    pub(super) from: u64,
    /// Where that audio ends, in samples. Its words end there at the latest.
    pub(super) until: u64,
    pub(super) span: Option<Range<u64>>,
    /// How long after the previous segment this one arrived. The pause, when
    /// either of them is untimed.
    pub(super) arrived_after: Duration,
    /// How the decode that delivered it read the boundary before it.
    pub(super) sentence_ended_before: Option<bool>,
    pub(super) closing: SentenceBoundary,
    pub(super) embedding: Option<Vec<f32>>,
}

impl Segment {
    /// Seconds into the recording.
    fn at(&self) -> u64 {
        canonical_duration(self.from).as_secs()
    }

    /// Where its audio ends in the recording, or where it began when nobody
    /// timed its words.
    pub(super) fn ended_at(&self) -> u64 {
        self.span.as_ref().map_or_else(
            || canonical_samples(Duration::from_secs(self.at())),
            |span| span.end,
        )
    }

    /// Whether it follows `previous` closely enough to be one utterance.
    pub(super) fn follows(&self, previous: &Self) -> bool {
        let ended = canonical_duration(previous.ended_at()).as_secs();
        self.at().saturating_sub(ended) < GAP_BREAK.as_secs()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Paragraph {
    pub(super) side: Side,
    /// Seconds into the recording at its first segment.
    pub(super) at: u64,
    /// Seconds into the recording where its audio ended.
    pub(super) ended: u64,
    /// The same two places, in samples. Without word times, they are the
    /// bounds of the audio it was decoded from.
    pub(super) span: Range<u64>,
    pub(super) is_timed: bool,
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
/// label takes a neighbour's on their side, and neighbours left with one label
/// and no real pause between them read as one.
pub(super) fn relabeled(history: &[Paragraph], mut labels: Vec<Option<Label>>) -> Vec<Paragraph> {
    labels.resize(history.len(), None);
    // A neighbour on the other side says nothing about who speaks.
    let theirs: Vec<usize> = (0..history.len())
        .filter(|&index| history[index].side == Side::Theirs)
        .collect();
    let mut voices: Vec<_> = theirs.iter().map(|&index| labels[index].take()).collect();
    crate::speaker::settle(&mut voices, |index| {
        theirs.get(index + 1).is_some_and(|&next| {
            let ended = history[theirs[index]].ended;
            history[next].at.saturating_sub(ended) < GAP_BREAK.as_secs()
        })
    });
    for (index, voice) in theirs.into_iter().zip(voices) {
        labels[index] = voice;
    }
    let mut relabeled: Vec<Paragraph> = Vec::new();
    for (paragraph, label) in history.iter().zip(labels) {
        match relabeled.last_mut() {
            Some(last)
                if last.side == paragraph.side
                    && last.label == label
                    && !paragraph.after_break
                    && paragraph.at.saturating_sub(last.ended) <= 1 =>
            {
                last.text.push(' ');
                last.text.push_str(&paragraph.text);
                last.ended = paragraph.ended;
                last.span.end = paragraph.span.end;
                last.is_timed &= paragraph.is_timed;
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
    last_boundary: SentenceBoundary,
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

    /// Drops the paragraphs of your side that have audio in `range`. Returns
    /// the index of the first one in [`Self::all`].
    pub(super) fn erase_yours(&mut self, range: &Range<u64>) -> Option<usize> {
        let is_erased = |paragraph: &Paragraph| {
            paragraph.side == Side::Yours
                && paragraph.span.start < range.end
                && range.start < paragraph.span.end
        };
        let first = self.all().position(is_erased)?;
        self.closed.retain(|paragraph| !is_erased(paragraph));
        self.open.take_if(|open| is_erased(open));
        Some(first)
    }

    pub(super) fn add(&mut self, segment: &Segment, label: Option<&Label>) -> ParagraphJoin {
        // The pause is read off the recording. Arrivals also wait on the
        // decoder, which says nothing of the speaker. Unless both segments
        // were timed, only their arrivals are known.
        let pause = match (self.last_heard_to, &segment.span) {
            (Some(heard_to), Some(span)) => canonical_duration(span.start.saturating_sub(heard_to)),
            _ => segment.arrived_after,
        };
        let open_len = self.open.as_ref().map_or(0, |open| open.text.len());
        let speaker_changed = self
            .open
            .as_ref()
            .is_some_and(|open| open.side != segment.side || open.label.as_ref() != label);
        let goes_on = segment.sentence_ended_before == Some(false);
        let breaks = breaks_before(pause, open_len, self.last_boundary.ended() && !goes_on);
        if speaker_changed || breaks {
            self.close();
        }
        let join = if let Some(open) = &mut self.open {
            let join = if goes_on && matches!(self.last_boundary, SentenceBoundary::Marked(_)) {
                open.text.pop();
                ParagraphJoin::TakesBackClosingMark
            } else {
                ParagraphJoin::Continues
            };
            open.text.push(' ');
            join
        } else {
            ParagraphJoin::Starts
        };
        let paragraph = self.open.get_or_insert_with(|| Paragraph {
            side: segment.side,
            at: segment.at(),
            ended: segment.at(),
            span: segment.from..segment.from,
            is_timed: true,
            label: label.cloned(),
            after_break: breaks,
            text: String::new(),
            embedding: Vec::new(),
        });
        paragraph.text.push_str(segment.text.trim());
        // Where the paragraph's audio ends, not where its last segment began.
        // Both the settle rule and the coalescing in a rewrite measure the
        // gap to the next paragraph from here, and a start reads as a longer
        // pause than there was.
        paragraph.ended = canonical_duration(segment.ended_at())
            .as_secs()
            .max(segment.at());
        let heard_to = segment.span.as_ref().map_or(segment.until, |span| span.end);
        paragraph.span.end = paragraph.span.end.max(heard_to);
        paragraph.is_timed &= segment.span.is_some();
        if let Some(embedding) = &segment.embedding {
            paragraph.add_embedding(embedding);
        }
        self.last_heard_to = segment.span.as_ref().map(|span| span.end);
        self.last_boundary = segment.closing;
        join
    }
}

/// Whether an arriving segment closes the open paragraph, after `pause`.
///
/// A closing mark ends a sentence only while the segment's decode agrees:
/// a decode writes one at its window's end, and the next takes it back when
/// the speaker goes on.
fn breaks_before(pause: Duration, length: usize, sentence_ended: bool) -> bool {
    if length == 0 {
        return false;
    }
    if length >= MAX_PARAGRAPH_CHARS || pause >= GAP_BREAK {
        return true;
    }
    sentence_ended && (pause >= SENTENCE_GAP || length >= FULL_PARAGRAPH_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_break_on_pauses_sentence_ends_and_the_size_cap() {
        let cases = [
            (0, false, Duration::from_secs(60), false),
            (10, false, SENTENCE_GAP, false),
            (10, false, GAP_BREAK, true),
            (10, true, Duration::from_millis(200), false),
            (FULL_PARAGRAPH_CHARS, false, Duration::ZERO, false),
            (FULL_PARAGRAPH_CHARS, true, Duration::ZERO, true),
            (MAX_PARAGRAPH_CHARS, false, Duration::ZERO, true),
        ];
        for (length, ended, pause, expected) in cases {
            assert_eq!(
                breaks_before(pause, length, ended),
                expected,
                "{length} bytes, ended: {ended}, after {pause:?}"
            );
        }
    }
}
