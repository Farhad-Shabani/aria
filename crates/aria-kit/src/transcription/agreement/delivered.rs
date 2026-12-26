use super::{CARRIED_WORDS, HeardBoundary, Opening, Word, spoken_chars, without_closing_mark};

/// Delivered words a decode may hear again: carried words from before
/// the cut followed by this buffer's own.
#[derive(Default)]
pub(super) struct Delivered {
    words: Vec<Word>,
    /// How many of `words` went out before the buffer's cut.
    carried: usize,
    /// End of the last delivered word's audio, clamped against the prior
    /// end on `push` and overwritten on `retime`. `None` when the last
    /// delivered word is untimed so cuts do not drop or repeat it.
    through: Option<u64>,
}

/// Delivered slice a decode may hear again. Keeps `offset` private so
/// retiming indices stay owned by [`Delivered`].
pub(super) struct Expected<'a> {
    offset: usize,
    pub(super) words: &'a [Word],
    pub(super) clipped: bool,
}

impl Expected<'_> {
    pub(super) fn retiming(
        &self,
        opening: &Opening,
        previous: &[Word],
        current: &[Word],
    ) -> Retiming {
        let inserted = opening
            .inserted
            .or_else(|| self.confirmed_lead_in(opening, previous, current));
        Retiming {
            pairs: opening
                .pairs
                .iter()
                .map(|&(was, said)| (self.offset + was, said))
                .collect(),
            last_end: opening.last_matched_end,
            evidence: match inserted {
                Some(at) => Evidence::Inserted(at),
                None if opening.revised == 0 => Evidence::Confirmed,
                None => Evidence::Revised,
            },
        }
    }

    // At the opening there is no left anchor to prove a gap. Require both
    // readings to put the extra word on the same audio before the first match.
    fn confirmed_lead_in(
        &self,
        opening: &Opening,
        previous: &[Word],
        current: &[Word],
    ) -> Option<usize> {
        let &(0, at) = opening.pairs.first()? else {
            return None;
        };
        if at == 0 || self.offset != 0 || self.clipped {
            return None;
        }
        let anchor = &self.words[0];
        let matched = &current[at];
        if !anchor.says_same(matched) || !anchor.shares_audio(matched) {
            return None;
        }
        let before = anchor.source()?.start;
        let now = matched.source()?.start;
        previous.iter().zip(&current[..at]).position(|(old, new)| {
            old.inferred_from.is_none()
                && new.inferred_from.is_none()
                && old
                    .span
                    .as_ref()
                    .is_some_and(|span| !span.is_empty() && span.end <= before)
                && new
                    .span
                    .as_ref()
                    .is_some_and(|span| !span.is_empty() && span.end <= now)
                && old.shares_audio(new)
                && old.says_same(new)
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Evidence {
    Confirmed,
    Revised,
    Inserted(usize),
}

pub(super) struct Retiming {
    pairs: Vec<(usize, usize)>,
    last_end: Option<u64>,
    pub(super) evidence: Evidence,
}

impl Delivered {
    pub(super) fn words(&self) -> &[Word] {
        &self.words
    }

    pub(super) fn last(&self) -> Option<&Word> {
        self.words.last()
    }

    pub(super) fn through(&self) -> Option<u64> {
        self.through
    }

    pub(super) fn own(&self) -> &[Word] {
        &self.words[self.carried..]
    }

    pub(super) fn since_lookback(&self, from: u64) -> Expected<'_> {
        let offset = self
            .words
            .iter()
            .rposition(|word| word.span.as_ref().is_some_and(|span| span.end <= from))
            .map_or(0, |before| before + 1);
        let words = &self.words[offset..];
        let clipped = words
            .first()
            .and_then(|word| word.span.as_ref())
            .is_some_and(|span| span.start < from);
        Expected {
            offset,
            words,
            clipped,
        }
    }

    pub(super) fn past_cut(&self, start: u64) -> Expected<'_> {
        let offset = self.words[..self.carried]
            .iter()
            .rposition(|word| word.span.as_ref().is_none_or(|span| span.end <= start))
            .map_or(0, |before| before + 1);
        Expected {
            offset,
            words: &self.words[offset..],
            clipped: false,
        }
    }

    pub(super) fn push(&mut self, words: &[Word], before: &HeardBoundary) {
        let Some(last) = words.last() else {
            return;
        };
        if before.ended() == Some(false)
            && let Some(prior) = self.words.last_mut()
        {
            prior.text.truncate(without_closing_mark(&prior.text).len());
        }
        self.through = last
            .span
            .as_ref()
            .map(|span| span.end.max(self.through.unwrap_or(0)));
        self.words.extend_from_slice(words);
    }

    /// Overwrites delivered spans from a later decode because the decode
    /// that delivered a word heard it at its window edge, where timing is
    /// worst.
    pub(super) fn retime(&mut self, retiming: &Retiming, words: &[Word]) {
        for &(delivered, said) in &retiming.pairs {
            if let Some(word) = words.get(said) {
                self.retime_word(delivered, word);
            }
        }
        if let Some(end) = retiming.last_end {
            self.through = Some(end);
        }
    }

    pub(super) fn retime_last(&mut self, word: &Word) {
        if let Some(last) = self.words.len().checked_sub(1) {
            self.retime_word(last, word);
        }
    }

    fn retime_word(&mut self, index: usize, heard: &Word) {
        let (Some(word), Some(span)) = (self.words.get_mut(index), &heard.span) else {
            return;
        };
        if heard.inferred_from.is_some() || !spoken_chars(&word.text).eq(spoken_chars(&heard.text))
        {
            return;
        }
        word.span = Some(span.clone());
        word.inferred_from = None;
        if index + 1 == self.words.len() {
            self.through = Some(span.end);
        }
    }

    pub(super) fn carry_past(mut self, lookback: u64) -> Self {
        let heard_again = self
            .words
            .iter()
            .rposition(|word| word.span.as_ref().is_none_or(|span| span.end <= lookback))
            .map_or(0, |before| before + 1);
        let kept = heard_again.min(self.words.len().saturating_sub(CARRIED_WORDS));
        let words = self.words.split_off(kept);
        Self {
            carried: words.len(),
            words,
            through: self.through,
        }
    }

    /// Keeps a closing mark only when the words before it match this
    /// buffer's delivered words in place.
    pub(super) fn boundary_before(&self, words: &[Word], at: usize) -> Option<HeardBoundary> {
        let boundary = boundary_at(words, at)?;
        if boundary.marked_word().is_none() {
            return Some(boundary);
        }
        let before = &words[..at];
        let own = self.own();
        let in_place = own.len() == before.len()
            && own.iter().zip(before).all(|(delivered, heard)| {
                spoken_chars(&delivered.text).eq(spoken_chars(&heard.text))
            });
        Some(if in_place {
            boundary
        } else {
            boundary.unmarked()
        })
    }
}

pub(super) fn boundary_at(words: &[Word], at: usize) -> Option<HeardBoundary> {
    let (before, after) = words.split_at(at);
    Some(HeardBoundary::between(
        &before.last()?.text,
        after.first().map(|word| word.text.as_str()),
    ))
}
