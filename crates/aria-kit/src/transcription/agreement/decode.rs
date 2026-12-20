use std::cell::LazyCell;

use super::{
    Agreement, Decoded, MARKS, SpokenParts, SpokenWords, Word, WrittenNumber, without_closing_mark,
};

pub(super) fn split_extension(decoded: &mut Decoded, delivered: &[Word], cut: u64) {
    let Some(span) = delivered.last().and_then(|word| word.span.as_ref()) else {
        return;
    };
    let start = span.end.max(cut);
    let found = decoded.words().iter().enumerate().find_map(|(at, joined)| {
        let said = joined.span.as_ref()?;
        // Timing drift alone can move a repeated word across the boundary.
        if said.start + Word::DRIFT >= span.end
            || said.end <= start + Word::DRIFT
            || !joined.text.contains('.')
        {
            return None;
        }
        let (tail, rest) = extension(joined, delivered)?;
        let prefix: Vec<Word> = tail
            .iter()
            .map(|word| Word::new(without_closing_mark(&word.text), word.span.clone()))
            .collect();
        let rest_word = Word::new(rest, Some(start..said.end));
        Some((at, prefix, rest_word))
    });
    if let Some((at, prefix, rest_word)) = found {
        let delivered_count = prefix.len();
        decoded.replace_split(at, delivered_count, prefix, rest_word);
    }
}

pub(super) fn split_merged(decoded: &mut Decoded, last: &Word, waiting: &[Word]) -> bool {
    let run = || std::iter::once(last).chain(waiting);
    let parts: Vec<_> = run().map(|word| SpokenParts::of(&word.text)).collect();
    let spoken = LazyCell::new(|| SpokenWords::from_words(run().map(|word| word.text.as_str())));
    let found = decoded.words().iter().enumerate().find_map(|(at, merged)| {
        let count = SpokenParts::of(&merged.text)
            .said_in(&parts)
            .filter(|&count| count >= 2)
            .or_else(|| {
                WrittenNumber::parse(&merged.text)?
                    .said_in(&spoken, 0)
                    .filter(|&count| count >= 2)
            })?;
        let spanned: Vec<Word> = run().take(count).cloned().collect();
        if merged.span.is_none()
            || spanned.iter().any(|word| word.span.is_none())
            || !Word::runs_match_audio(&spanned, std::slice::from_ref(merged))
        {
            return None;
        }
        let tail = waiting[count - 2].clone().with_marks_of(merged);
        let prefix: Vec<Word> = run().take(count - 1).cloned().collect();
        Some((at, prefix, tail))
    });
    if let Some((at, prefix, tail)) = found {
        decoded.replace_split(at, 1, prefix, tail);
        return true;
    }
    false
}

impl Agreement {
    pub(super) fn split_compound(&self, decoded: &mut Decoded, first_new: usize) {
        let Some(merged) = decoded.words()[..first_new].last() else {
            return;
        };
        let (Some(last), [next, ..]) = (self.delivered.last(), self.waiting()) else {
            return;
        };
        if !merged.shares_audio(last) || !merged.shares_audio(next) {
            return;
        }
        let mut letters = merged
            .text
            .trim_end_matches(MARKS)
            .chars()
            .flat_map(char::to_lowercase);
        for word in [last, next] {
            let part = word.text.trim_end_matches(MARKS);
            if part.is_empty() || !part.chars().all(char::is_alphabetic) {
                return;
            }
            if !part
                .chars()
                .flat_map(char::to_lowercase)
                .all(|ch| letters.next() == Some(ch))
            {
                return;
            }
        }
        if letters.next().is_none() {
            let suffix = next.clone().with_marks_of(merged);
            decoded.replace_split(first_new - 1, 1, std::iter::once(last.clone()), suffix);
        }
    }
}

fn extension<'a, 'b>(joined: &'a Word, delivered: &'b [Word]) -> Option<(&'b [Word], &'a str)> {
    let heard = delivered
        .iter()
        .rev()
        .take_while(|word| joined.shares_audio(word))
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
    let suffix = if opened.ends_with('.') {
        rest
    } else {
        rest.strip_prefix('.')?
    };
    if !suffix.starts_with(char::is_alphanumeric)
        || !tail
            .iter()
            .all(|word| without_closing_mark(&word.text).ends_with(char::is_alphanumeric))
    {
        return None;
    }
    Some((tail, rest))
}
