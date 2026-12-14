use super::opening::shares_audio;
use super::{SpokenParts, Word};

/// One decode's words. A word that joins delivered words, as `Cargo.toml`
/// after a delivered `Cargo`, stands split into those words and its
/// extension until the extension goes out.
#[derive(Default)]
pub(super) struct Decode {
    words: Vec<Word>,
    extension: Option<Extension>,
}

#[derive(Clone)]
pub(super) struct Extension {
    at: usize,
    /// How many delivered words the joined word says again.
    pub(super) replaces: usize,
    pub(super) whole: Word,
}

impl From<Vec<Word>> for Decode {
    fn from(words: Vec<Word>) -> Self {
        Self {
            words,
            extension: None,
        }
    }
}

impl Decode {
    pub(super) fn words(&self) -> &[Word] {
        &self.words
    }

    pub(super) fn into_words(self) -> Vec<Word> {
        self.words
    }

    pub(super) fn extension_at(&self) -> Option<usize> {
        self.extension.as_ref().map(|extension| extension.at)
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
                let split = Word::new(rest, Some(start..said.end));
                self.extension = Some(Extension {
                    at: at + tail.len(),
                    replaces: tail.len(),
                    whole: std::mem::replace(joined, split),
                });
                self.words.splice(at..at, tail.iter().cloned());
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
        let added = words.len() - 1;
        self.words.splice(at..=at, words);
        if let Some(extension) = self
            .extension
            .as_mut()
            .filter(|extension| extension.at > at)
        {
            extension.at += added;
        }
        true
    }

    pub(super) fn discard_before(&mut self, at: usize) {
        self.words.drain(..at);
        self.extension = self.extension.take().and_then(|mut extension| {
            extension.at = extension.at.checked_sub(at)?;
            Some(extension)
        });
    }

    pub(super) fn restore_prefix(&mut self, previous: &Self, count: usize) {
        self.words
            .splice(..0, previous.words[..count].iter().cloned());
        if let Some(extension) = &mut self.extension {
            extension.at += count;
        } else if let Some(extension) = &previous.extension
            && extension.at < count
        {
            self.extension = Some(extension.clone());
        }
    }

    pub(super) fn truncate(&mut self, len: usize) {
        self.words.truncate(len);
        self.extension = self.extension.take().filter(|extension| extension.at < len);
    }

    pub(super) fn confirm_extension(&mut self, previous: &mut Self, from: usize, at: usize) {
        // A separate ".toml" confirms the suffix but carries no copy of "cargo.toml".
        if self.extension.is_none()
            && let Some(mut extension) = previous.take_extension_at(from)
        {
            let suffix = &self.words[at];
            extension.at = at;
            extension.whole = extension.whole.with_marks_of(suffix);
            if let (Some(whole), Some(said)) = (&mut extension.whole.span, &suffix.span) {
                whole.end = said.end;
            }
            self.extension = Some(extension);
        }
    }

    pub(super) fn take_extension_at(&mut self, at: usize) -> Option<Extension> {
        self.extension.take_if(|extension| extension.at == at)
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
    let extension = if opened.ends_with('.') {
        rest
    } else {
        rest.strip_prefix('.')?
    };
    if !extension.starts_with(char::is_alphanumeric)
        || !tail
            .iter()
            .all(|word| word.text.ends_with(char::is_alphanumeric))
    {
        return None;
    }
    Some((tail, rest))
}
