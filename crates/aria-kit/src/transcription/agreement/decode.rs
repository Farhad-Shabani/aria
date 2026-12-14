use super::super::sentences::{ends_sentence, without_closing_mark};
use super::opening::shares_audio;
use super::{SpokenParts, Word};

#[derive(Default)]
pub(super) struct Decode {
    words: Vec<Word>,
}

impl From<Vec<Word>> for Decode {
    fn from(words: Vec<Word>) -> Self {
        Self { words }
    }
}

impl Decode {
    pub(super) fn words(&self) -> &[Word] {
        &self.words
    }

    pub(super) fn into_words(self) -> Vec<Word> {
        self.words
    }

    pub(super) fn ended_before(&self, at: usize) -> Option<bool> {
        at.checked_sub(1)
            .map(|before| ends_sentence(&self.words[before].text))
    }

    /// Splits the first word that says the last `delivered` words again and
    /// goes on past them, as `Cargo.toml` after `Cargo`, into those words
    /// and its extension.
    pub(super) fn split_extension(&mut self, delivered: &[Word], cut: u64) {
        let Some(through) = delivered
            .last()
            .and_then(|word| word.span.as_ref())
            .map(|span| span.end)
        else {
            return;
        };
        let start = through.max(cut);
        for (at, joined) in self.words.iter_mut().enumerate() {
            let Some(said) = &joined.span else { continue };
            // Timing drift alone can move a repeated word across the boundary.
            if said.start + Word::DRIFT >= through
                || said.end <= start + Word::DRIFT
                || !joined.text.contains('.')
            {
                continue;
            }
            if let Some((tail, rest)) = extension(joined, delivered) {
                *joined = Word::new(rest, Some(start..said.end));
                self.words.splice(
                    at..at,
                    tail.iter()
                        .map(|word| Word::new(without_closing_mark(&word.text), word.span.clone())),
                );
                break;
            }
        }
    }

    /// Splits a word that says `last` and the `waiting` words after it as
    /// one back into them. Whether it found one.
    pub(super) fn split_merged(&mut self, last: &Word, waiting: &[Word]) -> bool {
        let Some((at, words)) = merged(&self.words, last, waiting) else {
            return false;
        };
        self.words.splice(at..=at, words);
        true
    }

    pub(super) fn discard_before(&mut self, at: usize) {
        self.words.drain(..at);
    }

    pub(super) fn restore_prefix(&mut self, previous: &Self, count: usize) {
        self.words
            .splice(..0, previous.words[..count].iter().cloned());
    }

    pub(super) fn truncate(&mut self, len: usize) {
        self.words.truncate(len);
    }
}

fn merged(current: &[Word], last: &Word, waiting: &[Word]) -> Option<(usize, Vec<Word>)> {
    let run = || std::iter::once(last).chain(waiting);
    let parts: Vec<_> = run().map(|word| SpokenParts::of(&word.text)).collect();
    current.iter().enumerate().find_map(|(at, merged)| {
        let count = SpokenParts::of(&merged.text).said_in(&parts)?;
        if count < 2
            || !shares_audio(merged, std::slice::from_ref(last))
            || !shares_audio(merged, &waiting[..count - 1])
        {
            return None;
        }
        let mut words: Vec<_> = run().take(count).cloned().collect();
        let last = words.pop()?.with_marks_of(merged);
        words.push(last);
        Some((at, words))
    })
}

fn extension<'a, 'b>(joined: &'a Word, delivered: &'b [Word]) -> Option<(&'b [Word], &'a str)> {
    let heard = delivered
        .iter()
        .rev()
        .take_while(|word| shares_audio(joined, std::slice::from_ref(word)))
        .count();
    let whole = SpokenParts::of(&joined.text);
    let (tail, rest) = (1..=heard).find_map(|count| {
        let (before, tail) = delivered.split_at(delivered.len() - count);
        // A repeated letter can match the wrong end of a spelled name.
        if before
            .last()
            .is_some_and(|word| word.overlaps_past_drift(joined))
        {
            return None;
        }
        let parts: Vec<SpokenParts> = tail
            .iter()
            .map(|word| SpokenParts::of(&word.text))
            .collect();
        Some((tail, whole.rest_after(&parts)?))
    })?;
    let (opened, rest) = joined.text.split_at(joined.text.len() - rest.len());
    if !extends(opened, rest)
        || !tail
            .iter()
            .all(|word| without_closing_mark(&word.text).ends_with(char::is_alphanumeric))
    {
        return None;
    }
    Some((tail, rest))
}

fn extends(stem: &str, rest: &str) -> bool {
    if stem.ends_with('.') {
        rest.starts_with(char::is_alphanumeric)
    } else {
        rest.strip_prefix('.')
            .is_some_and(|suffix| suffix.starts_with(char::is_alphanumeric))
    }
}
