use std::cell::LazyCell;

use super::super::layer::{remainder_after, remaining_digits};
use super::{
    Agreement, Decoded, JoinedRest, MARKS, Opening, SpokenParts, SpokenWords, Word, WrittenNumber,
    ends_sentence, hyphenated_letters, is_capital, pieces_said, spoken, without_closing_mark,
};

pub(super) fn split_merged(decoded: &mut Decoded, delivered: &[Word], waiting: &[Word], cut: u64) {
    if waiting.is_empty()
        && !delivered.last().is_some_and(Word::holds_digit_or_symbol)
        && !decoded.words().iter().any(Word::holds_digit_or_symbol)
    {
        return;
    }
    let touched = |merged: &Word| merged.trailing_touched(delivered).max(1);
    let Some(longest) = decoded.words().iter().map(touched).max() else {
        return;
    };
    let run: Vec<&Word> = delivered[delivered.len() - longest..]
        .iter()
        .chain(waiting)
        .collect();
    // A period can mark the end of the audio window, not the sentence.
    let texts: Vec<&str> = run
        .iter()
        .enumerate()
        .map(|(at, word)| match at < longest {
            true => without_closing_mark(&word.text),
            false => &word.text,
        })
        .collect();
    let parts: Vec<_> = texts.iter().map(|text| SpokenParts::of(text)).collect();
    let spoken = LazyCell::new(|| SpokenWords::from_words(texts.iter().copied()));
    let found = decoded.words().iter().enumerate().find_map(|(at, merged)| {
        let end = merged.span.as_ref()?.end;
        if !merged.shares_audio(delivered.last()?) {
            return None;
        }
        let merged_parts = SpokenParts::of(&merged.text);
        let number = WrittenNumber::parse(&merged.text);
        let touched = merged.trailing_touched(delivered);
        let unsaid = LazyCell::new(|| unsaid_of(touched, &decoded.words()[..at], delivered).len());
        (1..=touched).find_map(|out| {
            let from = longest - out;
            let past_out = |&count: &usize| count > out;
            let whole = merged_parts
                .said_in_window(&parts[from..], |count| {
                    run[from..from + count]
                        .iter()
                        .all(|old| merged.shares_audio(old))
                })
                .filter(past_out)
                .or_else(|| number.as_ref()?.said_in(&spoken, from).filter(past_out))
                .or_else(|| {
                    let next = waiting.first()?;
                    if run[from..longest]
                        .iter()
                        .any(|word| word.holds_digit_or_symbol())
                    {
                        return None;
                    }
                    let digits = remaining_digits(
                        merged.text.trim_end_matches(MARKS),
                        texts[from..longest].iter().copied(),
                    )?;
                    super::says_same(digits, &next.text).then_some(out + 1)
                });
            let whole = whole
                .or_else(|| {
                    pieces_said(&merged.text, texts[from..].iter().copied()).filter(past_out)
                })
                .or_else(|| {
                    let next = waiting.first()?;
                    let tail = merged_parts
                        .rest_after(&parts[from..longest])?
                        .strip_prefix('-')?
                        .trim_end_matches(MARKS);
                    (!tail.is_empty()
                        && tail.chars().all(char::is_alphabetic)
                        && super::says_same(tail, &next.text)
                        && merged.covers(next))
                    .then_some(out + 1)
                });
            let literal = ends_sentence(&delivered.last()?.text)
                .then(|| merged_parts.rest_after(&parts[from..longest]))
                .flatten()
                .filter(|rest| rest.starts_with('.'));
            let (count, rest) = match whole {
                Some(_) if literal.is_some() => (out, literal),
                Some(count) => (count, None),
                None => {
                    let (count, rest) = extension(
                        merged,
                        &merged_parts,
                        &parts[from..],
                        delivered,
                        out,
                        waiting,
                    )?;
                    (count, Some(rest))
                }
            };
            if out > *unsaid {
                return None;
            }
            let mut said: Vec<Word> = run[from..from + count]
                .iter()
                .zip(&texts[from..])
                .map(|(word, &text)| word.with_text_from(text, merged))
                .collect();
            if let Some(rest) = rest {
                let start = said.last()?.span.as_ref()?.end.max(cut);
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
            let mut tail = said.pop()?;
            if rest.is_none() {
                tail = tail.with_marks_of(merged);
                if merged_parts.is_dotted_initials() {
                    let end = tail.text.trim_end_matches(MARKS).len();
                    if tail.text[end..].starts_with('.') && ends_sentence(&tail.text[..=end]) {
                        tail.text.remove(end);
                    }
                }
            }
            Some((at, out, said, tail))
        })
    });
    if let Some((at, out, prefix, tail)) = found {
        decoded.replace_split(at, out, prefix, tail);
    }
}

fn extension<'a>(
    joined: &Word,
    written: &'a SpokenParts,
    parts: &[SpokenParts],
    delivered: &[Word],
    out: usize,
    waiting: &[Word],
) -> Option<(usize, &'a str)> {
    let (before, typed) = delivered.split_at(delivered.len() - out);
    // A repeated letter can match the wrong end of a spelled name.
    if before
        .last()
        .is_some_and(|word| word.overlaps_past_drift(joined))
    {
        return None;
    }
    let heard = waiting
        .iter()
        .take_while(|w| joined.shares_audio(w))
        .count();
    let dotted = written
        .rest_after(&parts[..out])
        .filter(|s| s.starts_with('.'));
    if let Some(rest) = dotted {
        if !rest[1..].starts_with(char::is_alphanumeric)
            || !typed.iter().all(|word| {
                joined.shares_audio(word)
                    && without_closing_mark(&word.text).ends_with(char::is_alphanumeric)
            })
        {
            return None;
        }
        // A separately timed separator can place a short stem even
        // when drift alone could account for its overlap.
        let said_dot = heard > 0 && written.rest_after(&parts[..=out]).is_some();
        if !said_dot && !joined.overlaps_past_drift(typed.last()?) {
            return None;
        }
        if ends_sentence(&typed.last()?.text) {
            return Some((out, rest));
        }
    }
    (out..=out + heard).rev().find_map(|count| {
        let rest = written.rest_after(&parts[..count])?;
        // A separator alone locates the stem, but belongs with the
        // written suffix until a word of that suffix was heard too.
        let is_new = match dotted {
            Some(dotted) => {
                count == out || dotted.strip_suffix(rest)?.contains(char::is_alphanumeric)
            }
            None => {
                count > out
                    || !joined
                        .text
                        .strip_suffix(rest)?
                        .ends_with(char::is_alphanumeric)
            }
        };
        let suffix = rest.strip_prefix('.').unwrap_or(rest);
        (is_new && suffix.starts_with(char::is_alphanumeric)).then_some((count, rest))
    })
}

pub(super) fn revises_spelling(waiting: &[Word], said: &[Word]) -> bool {
    let letters = |word: &Word| is_capital(word.text.trim_end_matches(MARKS));
    waiting.len() == said.len()
        && waiting.iter().chain(said).all(letters)
        && waiting
            .iter()
            .zip(said)
            .all(|(old, new)| !old.lies_apart_from(new))
        && waiting[0].shares_audio(&said[0])
}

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

fn capital_run(text: &str) -> Option<&str> {
    let name = text.trim_end_matches(MARKS);
    (name.chars().nth(1).is_some() && name.chars().all(char::is_uppercase)).then_some(name)
}

impl Word {
    fn extends_spelling(&self, delivered: &[Self]) -> bool {
        let Some(name) = capital_run(&self.text) else {
            return false;
        };
        name.char_indices()
            .skip(1)
            .take(delivered.len())
            .any(|(end, _)| {
                name[..end]
                    .chars()
                    .rev()
                    .zip(delivered.iter().rev())
                    .all(|(letter, word)| word.text.trim_end_matches(MARKS).chars().eq([letter]))
            })
    }

    fn inside(&self, joined: &Self) -> Self {
        self.with_text_from(without_closing_mark(&self.text), joined)
    }

    fn with_text_from(&self, text: &str, joined: &Self) -> Self {
        let mut word = Self {
            text: text.to_owned(),
            span: self.span.clone(),
            inferred_from: self.inferred_from.clone(),
        };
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

// If a letter can move into the gap without changing the order,
// its timing is ambiguous.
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
        let name = capital_run(&word.text)?;
        let last = name.char_indices().next_back()?.0;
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
    if !can_split || common == 0 {
        for old in earlier.skip(typed) {
            if let Some(source) = &old.inferred_from
                && old.says_same(word)
            {
                include_source(
                    word.inferred_from.get_or_insert_with(|| span.clone()),
                    source,
                );
            }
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
    if common < typed {
        return None;
    }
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
    // The gap locates the letter in the text. Check the speaker over the whole token.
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

/// Splits a word that joins the end of the typed text to what follows it: the
/// typed words again, then the rest as a word of its own. Returns the joined
/// word, how many typed words it says and what becomes of its rest, if any.
pub(super) fn split_straddling(
    decoded: &mut Decoded,
    agreement: &Agreement,
) -> Option<(Word, usize, JoinedRest)> {
    let (delivered, waiting) = (agreement.delivered.words(), agreement.waiting());
    let last = delivered.last()?;
    let next = waiting.first();
    let words = decoded.words();
    let found = words.iter().enumerate().find_map(|(at, word)| {
        let covers_next = next.is_some_and(|next| word.covers(next));
        let covers_last = word.covers(last);
        // Two decodes can time it just past the word it opens with.
        let opens_with_last = || {
            let typed = without_closing_mark(&last.text);
            covers_next
                && !word.lies_apart_from(last)
                && remainder_after(&word.text, &[typed]).is_some_and(|rest| !rest.text.is_empty())
        };
        if !covers_last && !opens_with_last() {
            return None;
        }
        let end = word.span.as_ref()?.end;
        let start = last.span.as_ref()?.end;
        if !covers_next
            && (end <= start
                || agreement.candidate.words()[..agreement.words_out]
                    .last()
                    .is_some_and(|previous| previous.says_same(word)))
        {
            return None;
        }
        if word.says_same(last) || next.is_some_and(|next| word.says_same(next)) {
            return None;
        }
        let structured = word.holds_digit_or_symbol();
        if !structured && capital_run(&word.text).is_none() {
            return None;
        }
        // Its edges drift, so it may say a word it only touches.
        let touched = unsaid_of(word.trailing_touched(delivered), &words[..at], delivered);
        if touched.is_empty() || !structured && !word.extends_spelling(touched) {
            return None;
        }
        // A timestamp can cross the boundary even when the word doesn't.
        let only_runs_long = word.repeats_number(touched)
            || (0..touched.len()).any(|from| says_all_of(&words[..=at], &touched[from..]));
        if only_runs_long {
            return None;
        }
        // Once the suffix has gone out, the same join can span several
        // delivered words without adding anything to them.
        if Opening::of(touched, false, &[], std::slice::from_ref(word), None)
            .last_matched_end
            .is_some()
        {
            return None;
        }
        let covered = word.trailing_covered(touched);
        let unsaid = &touched[touched.len() - covered.max(1)..];
        if covers_next
            && words[..at]
                .last()
                .is_some_and(|before| before.shares_audio(last))
            && next.is_some_and(|next| word.continues_word(next))
        {
            let joined = SpokenParts::of(&word.text);
            if !unsaid.iter().any(|old| {
                joined.fragments(std::iter::once(old.text.as_str())) != 0
                    || word.continues_word(old)
            }) {
                return None;
            }
        }
        // A revision between measured fragments need not end exactly
        // on the last one. A new suffix still needs its own reading.
        if !covers_next && end - start <= Word::DRIFT {
            let parts: Vec<_> = unsaid
                .iter()
                .map(|old| SpokenParts::of(&old.text))
                .collect();
            if SpokenParts::of(&word.text).said_without_separators(&parts) {
                return None;
            }
        }
        if end > start + Word::DRIFT
            && covers_next
            && hyphenated_letters(&word.text).is_none()
            && let Some(parts) = hyphenated_suffix(word, unsaid)
        {
            let mut prefix: Vec<_> = unsaid.iter().map(|old| old.inside(word)).collect();
            prefix.extend(parts.map(|text| word.inferred(text, start..end)));
            let tail = prefix.pop()?.with_marks_of(word);
            return Some((at, unsaid.len(), prefix, tail, None));
        }
        // The rest must follow everything the join covers. A letter said twice
        // can also match the end of what was typed. A number can also say a
        // word its audio only comes close to, as `160` does the "a" of "a
        // hundred and sixty".
        let count = (word.trailing_touched(delivered) + 1).min(delivered.len());
        let nearby = unsaid_of(count, &words[..at], delivered);
        let (typed, rest) = (0..=touched.len() - unsaid.len())
            .map(|from| &touched[from..])
            .chain(std::iter::once(nearby))
            .find_map(|typed| {
                let texts: Vec<_> = typed
                    .iter()
                    .map(|old| without_closing_mark(&old.text))
                    .collect();
                Some((typed, Some(remainder_after(&word.text, &texts)?)))
            })
            .unwrap_or((unsaid, None));
        // "Four" may be no part of `49`, so where a doubt holds speech back,
        // the rest of such a number can't go out.
        let ends_in_digit =
            |text: &str| without_closing_mark(text).ends_with(|c: char| c.is_ascii_digit());
        let rest = rest.filter(|rest| {
            !(agreement.doubt.withholds()
                && rest.splits_run
                && rest.text.starts_with(|c: char| c.is_ascii_digit())
                && typed.last().is_some_and(|word| !ends_in_digit(&word.text)))
        });
        let mut prefix: Vec<_> = typed.iter().map(|old| old.inside(word)).collect();
        let tail = match rest.filter(|rest| !rest.text.is_empty()) {
            Some(rest) => {
                let mut tail = word.inferred(rest.text, start.min(end)..end.max(start));
                // An earlier decode may have heard it over more audio.
                if let Some(earlier) = next.filter(|next| next.says_same(&tail))
                    && let (Some(source), Some(span)) = (&mut tail.inferred_from, earlier.source())
                {
                    include_source(source, span);
                }
                tail
            }
            None => prefix.pop()?,
        };
        let reading = match rest {
            None => Some(JoinedRest::LeftOut),
            Some(rest) if rest.text.is_empty() => None,
            Some(rest) if rest.splits_run => Some(JoinedRest::Unsure),
            Some(_) => Some(JoinedRest::Owed),
        }
        .map(|rest| (word.clone(), typed.len(), rest));
        Some((at, typed.len(), prefix, tail, reading))
    });
    let (at, out, prefix, tail, reading) = found?;
    decoded.replace_split(at, out, prefix, tail);
    reading
}

fn hyphenated_suffix<'a>(
    joined: &'a Word,
    typed: &[Word],
) -> Option<impl Iterator<Item = &'a str>> {
    let mut rest = joined.text.trim_end_matches(MARKS);
    for word in typed {
        let (piece, tail) = rest.split_once('-')?;
        if piece.ends_with(MARKS) || !super::says_same(&word.text, piece) {
            return None;
        }
        rest = tail;
    }
    let pieces = rest.split('-');
    pieces
        .clone()
        .all(|s| !s.is_empty() && s.chars().all(char::is_alphabetic))
        .then_some(pieces)
}

fn unsaid_of<'a>(count: usize, before: &[Word], heard: &'a [Word]) -> &'a [Word] {
    let from = heard.len() - count;
    if count == 0 || before.is_empty() {
        return &heard[from..];
    }
    if before.len() < heard.len()
        && heard
            .iter()
            .zip(before)
            .all(|(old, new)| old.says_same(new) && old.shares_audio(new))
    {
        return &heard[from.max(before.len())..];
    }
    let opening = Opening::of(heard, false, &[], before, None);
    if opening.last_matched_end.is_some()
        && !heard[heard.len() - 1].lies_apart_from(&before[opening.words - 1])
    {
        return &[];
    }
    &heard[from.max(opening.aligned_through)..]
}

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
            let suffix = next
                .with_text_from(&next.text, merged)
                .with_marks_of(merged);
            decoded.replace_split(
                first_new - 1,
                1,
                std::iter::once(last.inside(merged)),
                suffix,
            );
        }
    }
}
