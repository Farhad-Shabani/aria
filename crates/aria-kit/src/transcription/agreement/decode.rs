use std::cell::LazyCell;

use super::super::layer::remaining_digits;
use super::{
    Agreement, Decoded, MARKS, SpokenParts, SpokenWords, Word, WrittenNumber, ends_sentence,
    hyphenated_letters, is_capital, pieces_said, said_through, spoken, without_closing_mark,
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
            .map(|word| word.with_text_from(without_closing_mark(&word.text), joined))
            .collect();
        let rest_word = joined.inferred(rest, start..said.end);
        Some((at, prefix, rest_word))
    });
    if let Some((at, prefix, rest_word)) = found {
        let delivered_count = prefix.len();
        decoded.replace_split(at, delivered_count, prefix, rest_word);
    }
}

/// Whether what is left of a joined word reads as a word, as `rs` or `.rs`.
fn opens_a_word(rest: &str) -> bool {
    rest.strip_prefix('.')
        .unwrap_or(rest)
        .starts_with(char::is_alphanumeric)
}

/// Splits a word of `decoded` that says delivered words and waiting ones
/// together, as `inbox-route` after "inbox dash" went out. What it says past
/// them becomes a word of its own.
pub(super) fn split_merged(decoded: &mut Decoded, delivered: &[Word], waiting: &[Word]) -> bool {
    if waiting.is_empty()
        && !delivered.last().is_some_and(Word::holds_digit_or_symbol)
        && !decoded.words().iter().any(Word::holds_digit_or_symbol)
    {
        return false;
    }
    let touched = |merged: &Word| merged.trailing_touched(delivered).max(1);
    let Some(longest) = decoded.words().iter().map(touched).max() else {
        return false;
    };
    let run: Vec<&Word> = delivered[delivered.len() - longest..]
        .iter()
        .chain(waiting)
        .collect();
    // A decode often closes on a period where its window ends. It ends no
    // sentence once a word joins across it.
    let texts: Vec<&str> = run
        .iter()
        .enumerate()
        .map(|(at, word)| match at < longest {
            true => without_closing_mark(&word.text),
            false => &word.text,
        })
        .collect();
    let is_closed = delivered
        .last()
        .is_some_and(|last| ends_sentence(&last.text));
    let parts: Vec<_> = texts.iter().map(|text| SpokenParts::of(text)).collect();
    let spoken = LazyCell::new(|| SpokenWords::from_words(texts.iter().copied()));
    let found = decoded.words().iter().enumerate().find_map(|(at, merged)| {
        let end = merged.span.as_ref()?.end;
        if merged.lies_apart_from(delivered.last()?) {
            return None;
        }
        let merged_parts = SpokenParts::of(&merged.text);
        let number = WrittenNumber::parse(&merged.text);
        let touched = merged.trailing_touched(delivered);
        let unsaid = unsaid_of(touched, &decoded.words()[..at], merged, delivered).len();
        if merged.text.contains('.')
            && extension(merged, delivered).is_some_and(|(_, rest)| rest.starts_with('.'))
        {
            return None;
        }
        (1..=unsaid.max(1)).find_map(|out| {
            // The decode already said the delivered word before this one.
            let is_said = out > unsaid;
            if is_closed && is_said {
                return None;
            }
            let from = longest - out;
            let past_out = |&count: &usize| count > out;
            let whole = merged_parts
                .said_in(&parts[from..])
                .filter(past_out)
                .or_else(|| number.as_ref()?.said_in(&spoken, from).filter(past_out));
            let (count, rest) = match whole {
                Some(count) => (count, None),
                None if is_said => return None,
                None => pieces_said(&merged.text, texts[from..].iter().copied())
                    .filter(past_out)
                    .map(|count| (count, None))
                    .or_else(|| {
                        // A repeated letter can match the wrong end of a
                        // spelled name.
                        let opens_inside = delivered[..delivered.len() - out]
                            .last()
                            .is_some_and(|word| word.overlaps_past_drift(merged));
                        if opens_inside {
                            return None;
                        }
                        (out..=run.len() - from).rev().find_map(|count| {
                            let rest = merged_parts.rest_after(&parts[from..from + count])?;
                            let opened = &merged.text[..merged.text.len() - rest.len()];
                            // Typed words alone may only have been revised, as
                            // "double" to `double-dash`, unless they end on a
                            // symbol the word goes on from.
                            let is_new = count > out || !opened.ends_with(char::is_alphanumeric);
                            (is_new && opens_a_word(rest)).then_some((count, Some(rest)))
                        })
                    })?,
            };
            let mut said: Vec<Word> = run[from..from + count]
                .iter()
                .zip(&texts[from..])
                .map(|(word, &text)| word.with_text_from(text, merged))
                .collect();
            if let Some(rest) = rest {
                let start = said.last()?.span.as_ref()?.end;
                if end <= start + Word::DRIFT {
                    return None;
                }
                said.push(merged.inferred(rest, start..end));
            }
            if said.iter().any(|word| word.span.is_none())
                || !Word::runs_match_audio(&said, std::slice::from_ref(merged))
            {
                return None;
            }
            let tail = said.pop()?.with_marks_of(merged);
            Some((at, out, said, tail))
        })
    });
    if let Some((at, out, prefix, tail)) = found {
        decoded.replace_split(at, out, prefix, tail);
        return true;
    }
    false
}

/// Splits a word that spells letters, as `R-I-N-A`, where some were already
/// heard apart. A recognizer writes them apart in one decode and hyphenated
/// in the next.
pub(super) fn split_spelled_letters(decoded: &mut Decoded, delivered: &[Word], waiting: &[Word]) {
    let mut at = 0;
    while at < decoded.words().len() {
        let word = &mut decoded.words[at];
        let Some(mut letters) = spelled_letters(word, delivered, waiting) else {
            at += 1;
            continue;
        };
        let count = letters.len();
        let tail = letters.pop().expect("a spelling has letters");
        decoded.replace_split(at, 0, letters, tail);
        at += count;
    }
}

impl Word {
    pub(super) fn with_text_from(&self, text: &str, joined: &Self) -> Self {
        let mut word = self.with_text(text);
        if let Some(source) = &mut word.inferred_from
            && let Some(span) = joined.inferred_from.as_ref().or(joined.span.as_ref())
        {
            include_source(source, span);
        }
        word
    }
}

fn include_source(source: &mut std::ops::Range<u64>, span: &std::ops::Range<u64>) {
    source.start = source.start.min(span.start);
    source.end = source.end.max(span.end);
}

// Match the same edge from the inside out. A letter that can move into
// the gap while preserving the order has no unique measurement.
fn fixed_edges<'a, I>(run: I, len: usize, prefix: usize, suffix: usize) -> (usize, usize)
where
    I: DoubleEndedIterator<Item = &'a str> + Clone,
{
    fn fixed<'a, I>(words: I, mut gap: usize, mut count: usize) -> usize
    where
        I: Iterator<Item = &'a str> + Clone,
    {
        let mut edge = words.clone().skip(gap).peekable();
        for word in words {
            if gap == 0 || count == 0 {
                break;
            }
            if edge.next_if_eq(&word).is_some() {
                count -= 1;
            } else {
                gap -= 1;
            }
        }
        count
    }

    let gap = len - prefix - suffix;
    if gap == 0 {
        return (prefix, suffix);
    }
    (
        fixed(run.clone().rev().skip(suffix), gap, prefix),
        fixed(run.skip(prefix), gap, suffix),
    )
}

fn spelled_letters(word: &mut Word, delivered: &[Word], waiting: &[Word]) -> Option<Vec<Word>> {
    let span = word.span.as_ref()?;
    let hyphenated = hyphenated_letters(&word.text);
    let explicit = hyphenated.is_some();
    let letters = hyphenated.or_else(|| {
        let name = word.text.trim_end_matches(MARKS);
        if !name.chars().all(char::is_uppercase) {
            return None;
        }
        let last = name.char_indices().next_back()?.0;
        if last == 0 {
            return None;
        }
        let mut parts: Vec<_> = name[..last].split_inclusive(char::is_uppercase).collect();
        parts.push(&word.text[last..]);
        Some(parts)
    })?;
    let through = waiting
        .iter()
        .rposition(|heard| word.covers(heard))
        .map_or(0, |i| i + 1);
    let heard = delivered.iter().chain(&waiting[..through]);
    let covered = heard
        .clone()
        .rev()
        .take_while(|heard| word.covers(heard))
        .count();
    let typed = covered.saturating_sub(through);
    let earlier = delivered[delivered.len() - typed..]
        .iter()
        .chain(&waiting[through.saturating_sub(covered)..through]);
    let heard = earlier.clone().map(|old| old.text.trim_end_matches(MARKS));
    let written = letters.iter().map(|part| part.trim_end_matches(MARKS));
    let capitals = covered != 0 && heard.clone().all(is_capital);
    let common = heard
        .clone()
        .zip(written.clone())
        .take_while(|(a, b)| a == b)
        .count();
    let can_split = explicit || (covered > typed && capitals && covered > 1);
    // Without an alignment the whole spelling needs one speaker, even
    // if the next decode repeats it as a single token.
    if can_split && capitals {
        word.inferred_from.get_or_insert_with(|| span.clone());
    }
    if !can_split || common == 0 || common < typed {
        for source in earlier.filter_map(|old| old.inferred_from.as_ref()) {
            include_source(
                word.inferred_from.get_or_insert_with(|| span.clone()),
                source,
            );
        }
        return None;
    }
    let (common, suffix) = if covered == letters.len() && common == covered {
        (common, 0)
    } else {
        let suffix = heard
            .clone()
            .rev()
            .zip(written.clone().rev())
            .take_while(|(a, b)| a == b)
            .count();
        let limit = covered.min(letters.len());
        let (prefix, suffix) = (common.min(limit - suffix), suffix.min(limit - common));
        let (left, right) = fixed_edges(heard, covered, prefix, suffix);
        let (start, end) = fixed_edges(written, letters.len(), prefix, suffix);
        (left.min(start), right.min(end))
    };
    let rest = &letters[common..];
    let remaining = covered - common;
    let mut earlier = earlier.peekable();
    let mut words = Vec::with_capacity(letters.len());
    for letter in &letters[..common] {
        words.push(earlier.next()?.with_text_from(letter, word));
    }
    if explicit
        && let [tail] = rest
        && let Some(last) = word.text.strip_suffix(tail)
        && let Some(separator) = last.strip_suffix('-')
    {
        let written = SpokenParts::of(&word.text[separator.len()..]);
        let parts: Vec<_> = earlier
            .clone()
            .map(|old| SpokenParts::of(&old.text))
            .collect();
        if written.said_in(&parts) == Some(remaining) {
            words.extend(earlier.map(|old| old.with_text_from(&old.text, word)));
            let end = words.pop()?.with_marks_of(word);
            words.push(end);
            return Some(words);
        }
    }
    let changed = rest.len() - suffix;
    if remaining > suffix
        && (changed == 0
            || earlier
                .by_ref()
                .take(remaining - suffix)
                .any(|old| !is_capital(old.text.trim_end_matches(MARKS))))
    {
        return None;
    }
    // A gap places a letter in the text. Only the whole token bounds its speaker.
    if changed != 0 {
        let start = words
            .last()
            .and_then(|old| old.span.as_ref())
            .map_or(span.start, |s| s.end);
        let end = earlier
            .peek()
            .and_then(|old| old.span.as_ref())
            .map_or(span.end, |s| s.start);
        let range = if start < end {
            start..end
        } else {
            span.clone()
        };
        words.extend(
            rest[..changed]
                .iter()
                .map(|letter| word.inferred(letter, range.clone())),
        );
    }
    words.extend(
        earlier
            .zip(&rest[changed..])
            .map(|(old, letter)| old.with_text_from(letter, word)),
    );
    Some(words)
}

pub(super) fn split_straddling(decoded: &mut Decoded, agreement: &Agreement) -> Result<(), usize> {
    let (delivered, waiting) = (agreement.delivered.words(), agreement.waiting());
    let Some(last) = delivered.last() else {
        return Ok(());
    };
    let next = waiting.first();
    let words = decoded.words();
    let found = words.iter().enumerate().find_map(|(at, word)| {
        if !word.covers(last) || !word.holds_digit_or_symbol() {
            return None;
        }
        let after = words.get(at + 1);
        if !next.is_some_and(|next| word.covers(next))
            && agreement.candidate.words()[..agreement.words_out]
                .last()
                .is_some_and(|previous| previous.says_same(word))
        {
            return None;
        }
        let unsaid = unsaid(&words[..at], word, delivered);
        // Its edges drift, so it may say a word it only touches.
        let touched = &delivered[delivered.len() - word.trailing_touched(delivered)..];
        // A word that says only what one side holds has its timing run
        // long into the other.
        let only_runs_long = word.says_same(last)
            || next.is_some_and(|next| word.says_same(next))
            || agreement.repeats_number(word)
            || (0..touched.len()).any(|from| says_all_of(&words[..=at], &touched[from..]));
        if only_runs_long || unsaid.is_empty() {
            return None;
        }
        let end = word.span.as_ref()?.end;
        let start = last.span.as_ref()?.end;
        if next.is_none() && end <= start {
            return None;
        }
        let corrected = (end > start + Word::DRIFT && hyphenated_letters(&word.text).is_none())
            .then(|| suffix_of(word, unsaid, next))
            .flatten();
        if let Some(parts) = corrected {
            let mut prefix = unsaid.to_vec();
            prefix.extend(
                parts
                    .into_iter()
                    .map(|text| word.inferred(text, start..end)),
            );
            let tail = prefix.pop()?.with_marks_of(word);
            return Some(Ok((at, unsaid.len(), prefix, tail)));
        }
        if let Some(next) = next
            && (!word.covers(next) || after.is_some_and(|after| after.says_same(next)))
        {
            return None;
        }
        Some(Err(at))
    });
    match found {
        Some(Ok((at, out, prefix, tail))) => decoded.replace_split(at, out, prefix, tail),
        Some(Err(at)) => return Err(at),
        None => {}
    }
    Ok(())
}

fn suffix_of<'a>(joined: &'a Word, typed: &[Word], next: Option<&Word>) -> Option<Vec<&'a str>> {
    let text = joined.text.trim_end_matches(MARKS);
    if text.contains('-') {
        // A hyphen alone cannot tell a new word from a revised spelling.
        if !joined.covers(next?) {
            return None;
        }
        let mut pieces = text.split('-');
        for word in typed {
            if !super::says_same(&word.text, pieces.next()?) {
                return None;
            }
        }
        let rest: Vec<_> = pieces.collect();
        return (!rest.is_empty()
            && rest
                .iter()
                .all(|s| s.chars().all(char::is_alphabetic) && !s.is_empty()))
        .then_some(rest);
    }
    // Only spoken words can continue as spoken digits. A written prefix
    // needs an attached suffix, which a separate word cannot express.
    if typed.iter().any(Word::holds_digit_or_symbol) {
        return None;
    }
    remaining_digits(
        text,
        typed.iter().map(|word| word.text.trim_end_matches(MARKS)),
    )
}

/// The last `heard` words whose audio `word` covers and which `before`, the
/// decode's words ahead of it, leaves unsaid.
fn unsaid<'a>(before: &[Word], word: &Word, heard: &'a [Word]) -> &'a [Word] {
    unsaid_of(word.trailing_covered(heard), before, word, heard)
}

/// [`unsaid`], for the last `count` of `heard`.
fn unsaid_of<'a>(count: usize, before: &[Word], word: &Word, heard: &'a [Word]) -> &'a [Word] {
    if count == 0 {
        return &[];
    }
    let opens = before.first().unwrap_or(word);
    let reheard = &heard[heard.len() - opens.trailing_from(heard)..];
    let count = (0..count)
        .find(|&count| {
            said_through(&reheard[..reheard.len().saturating_sub(count)], before).is_some()
        })
        .unwrap_or(count);
    &heard[heard.len() - count..]
}

/// Whether the last of `decode` says `words` and nothing else, written with
/// other hyphens and spaces or as a number.
fn says_all_of(decode: &[Word], words: &[Word]) -> bool {
    let Some(last) = decode.last() else {
        return false;
    };
    let said: String = words.iter().map(|word| spoken(&word.text)).collect();
    let mut rest = said.as_str();
    for word in decode.iter().rev() {
        match rest.strip_suffix(spoken(&word.text).as_str()) {
            Some("") => return true,
            Some(before) => rest = before,
            None => break,
        }
    }
    WrittenNumber::parse(&last.text).is_some_and(|number| {
        let spoken = SpokenWords::from_words(words.iter().map(|word| &*word.text));
        number.said_in(&spoken, 0) == Some(words.len())
    })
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
