use super::{CARRIED_WORDS, HeardBoundary, Word, lcp, spoken_chars, without_closing_mark};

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
    pub(super) fn retiming(&self, pairs: &[(usize, usize)], last_end: Option<u64>) -> Retiming {
        Retiming {
            pairs: pairs
                .iter()
                .map(|&(was, said)| (self.offset + was, said))
                .collect(),
            last_end,
        }
    }
}

pub(super) struct Retiming {
    pairs: Vec<(usize, usize)>,
    last_end: Option<u64>,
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
            let (Some(was), Some(heard)) = (self.words.get(delivered..), words.get(said..)) else {
                continue;
            };
            if lcp(was, heard) == 0 || heard[0].inferred_from.is_some() {
                continue;
            }
            let Some(span) = &heard[0].span else {
                continue;
            };
            self.words[delivered].span = Some(span.clone());
            self.words[delivered].inferred_from = None;
            if delivered + 1 == self.words.len() {
                self.through = Some(span.end);
            }
        }
        if let Some(end) = retiming.last_end {
            self.through = Some(end);
        }
    }

    pub(super) fn retime_last(&mut self, word: &Word) {
        let Some(last) = self.words.last_mut() else {
            return;
        };
        if lcp(std::slice::from_ref(last), std::slice::from_ref(word)) == 0 {
            return;
        }
        if let Some(span) = &word.span
            && word.inferred_from.is_none()
        {
            last.span = Some(span.clone());
            last.inferred_from = None;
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

    /// Keeps a closing mark on the word ending `before` only when `before`
    /// matches this buffer's delivered words in place.
    pub(super) fn boundary_before(&self, before: &[Word]) -> Option<HeardBoundary> {
        let boundary = HeardBoundary::after(&before.last()?.text);
        if boundary.ended() == Some(false) {
            return Some(boundary);
        }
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
