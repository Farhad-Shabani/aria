use super::{CARRIED_WORDS, HeardBoundary, Word, ends_at, lcp, spoken_chars, without_closing_mark};

/// Delivered words a decode may hear again: the last ones from before the
/// buffer's cut, then the buffer's own. Each keeps the timing of the latest
/// decode that said it again unchanged.
#[derive(Default)]
pub(super) struct Delivered {
    words: Vec<Word>,
    /// How many of `words` went out before the buffer's cut.
    carried: usize,
    /// Where the last delivered word's audio ends. `None` until a timed
    /// word is delivered, and again once an untimed one is, until a decode
    /// retimes it: its end is unknown, and a cut before it would deliver it
    /// twice.
    through: Option<u64>,
}

impl Delivered {
    pub(super) fn words(&self) -> &[Word] {
        &self.words
    }

    pub(super) fn through(&self) -> Option<u64> {
        self.through
    }

    /// The words that went out before the buffer's cut.
    pub(super) fn carried(&self) -> &[Word] {
        &self.words[..self.carried]
    }

    /// The buffer's own delivered words.
    pub(super) fn own(&self) -> &[Word] {
        &self.words[self.carried..]
    }

    /// Adds `words` as delivered. When speech `GoesOn` across the boundary
    /// before them, the last word delivered loses its closing mark.
    pub(super) fn record(&mut self, words: &[Word], before: &HeardBoundary) {
        if *before == HeardBoundary::GoesOn
            && let Some(last) = self.words.last_mut()
        {
            last.text.truncate(without_closing_mark(&last.text).len());
        }
        self.through = ends_at(words, self.through);
        self.words.extend_from_slice(words);
    }

    /// Takes the latest decode's timing for each delivered word it says
    /// again unchanged. The decode that delivered a word heard it at its
    /// window's edge, where timing is worst. `pairs` holds each delivered
    /// word said again with the word of `words` saying it.
    pub(super) fn retime(&mut self, pairs: &[(usize, usize)], words: &[Word]) {
        for &(delivered, said) in pairs {
            if lcp(&self.words[delivered..], &words[said..]) == 0 {
                continue;
            }
            let Some(span) = &words[said].span else {
                continue;
            };
            self.words[delivered].span = Some(span.clone());
            if delivered + 1 == self.words.len() {
                self.through = Some(span.end);
            }
        }
    }

    /// The history the next buffer keeps: the delivered words a decode
    /// from `lookback` may hear again, never fewer than `CARRIED_WORDS`.
    pub(super) fn carry_past(&mut self, lookback: u64) -> Self {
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

    /// How the decode wrote the word before `at`. Its mark stays only when
    /// the words before `at` are the buffer's own delivered words, in
    /// place, so the marked word sits where the last one delivered does.
    /// `None` when `at` opens `words`.
    pub(super) fn boundary_before(&self, words: &[Word], at: usize) -> Option<HeardBoundary> {
        let boundary = HeardBoundary::after(&words[at.checked_sub(1)?].text);
        if boundary == HeardBoundary::GoesOn {
            return Some(boundary);
        }
        let own = self.own();
        let in_place = own.len() == at
            && own.iter().zip(words).all(|(delivered, heard)| {
                spoken_chars(&delivered.text).eq(spoken_chars(&heard.text))
            });
        Some(if in_place {
            boundary
        } else {
            boundary.unmarked()
        })
    }
}
