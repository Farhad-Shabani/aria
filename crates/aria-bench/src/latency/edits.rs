//! When each word of an output's final text landed, replayed from the edits
//! the output reported.
//!
//! A word lands when it last became intact: the same characters, in order,
//! with a word boundary on each side. Characters keep their identity across
//! edits elsewhere, so typing the next word never moves an earlier word's
//! time, while replacing one of its letters does.

use std::collections::HashMap;
use std::ops::Range;

use aria_bench_driver::OutputEdit;

/// Punctuation that can sit at either edge of a word without being part of
/// it, so a closing period never delays the word before it. Symbols a word
/// can be written as, like `@` or `%`, are not here.
const EDGE_PUNCTUATION: &[char] = &[
    '.', ',', ';', ':', '!', '?', '…', '"', '\'', '“', '”', '‘', '’', '(', ')', '[', ']', '{', '}',
    '«', '»', '¿', '¡',
];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EditError {
    #[error("edit {index} is earlier than the edit before it")]
    OutOfOrder { index: usize },
    #[error("edit {index} replaces units {replaced:?} of a {length}-unit text")]
    OutOfRange {
        index: usize,
        replaced: Range<usize>,
        length: usize,
    },
    #[error("edit {index} splits a character")]
    SplitCharacter { index: usize },
    #[error("the edits do not produce the final text")]
    FinalTextDiffers,
}

/// A word of the final text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Token {
    /// Byte range in the final text.
    pub(super) range: Range<usize>,
    pub(super) landed_ns: u64,
}

/// Every word of `final_text` with the time it landed. The output starts
/// empty, as the field target leaves it after a reset.
pub(super) fn landed_tokens(
    edits: &[OutputEdit],
    final_text: &str,
) -> Result<Vec<Token>, EditError> {
    let mut tracked = TrackedText::default();
    for (index, edit) in edits.iter().enumerate() {
        if index > 0 && edit.at_ns < edits[index - 1].at_ns {
            return Err(EditError::OutOfOrder { index });
        }
        tracked.apply(index, edit)?;
    }
    if !tracked.text.iter().copied().eq(final_text.chars()) {
        return Err(EditError::FinalTextDiffers);
    }

    let words = word_ranges(&tracked.text);
    let final_ids: Vec<&[u32]> = words
        .iter()
        .map(|word| &tracked.ids[word.clone()])
        .collect();
    let by_first_id: HashMap<u32, usize> = final_ids
        .iter()
        .enumerate()
        .map(|(word, ids)| (ids[0], word))
        .collect();

    // The final words are only known once every edit has run, so a second
    // replay finds when each became intact for the last time.
    let mut replay = TrackedText::default();
    let mut intact_since: Vec<Option<u64>> = vec![None; words.len()];
    let mut intact = vec![false; words.len()];
    for (index, edit) in edits.iter().enumerate() {
        replay.apply(index, edit)?;
        intact.fill(false);
        for range in word_ranges(&replay.text) {
            if let Some(&word) = by_first_id.get(&replay.ids[range.start]) {
                intact[word] = replay.ids[range] == *final_ids[word];
            }
        }
        for (since, &intact) in intact_since.iter_mut().zip(&intact) {
            *since = if intact {
                since.or(Some(edit.at_ns))
            } else {
                None
            };
        }
    }

    let byte_offsets: Vec<usize> = final_text
        .char_indices()
        .map(|(offset, _)| offset)
        .chain([final_text.len()])
        .collect();
    Ok(words
        .into_iter()
        .zip(intact_since)
        .map(|(word, since)| Token {
            range: byte_offsets[word.start]..byte_offsets[word.end],
            landed_ns: since.expect("a final word is intact after the last edit"),
        })
        .collect())
}

/// The words of `text` as owned strings, split the way output text is.
pub(super) fn words(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    word_ranges(&chars)
        .into_iter()
        .map(|range| chars[range].iter().collect())
        .collect()
}

/// Runs of non-space characters, without their edge punctuation.
fn word_ranges(text: &[char]) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < text.len() {
        if text[start].is_whitespace() {
            start += 1;
            continue;
        }
        let run_end = start
            + text[start..]
                .iter()
                .take_while(|c| !c.is_whitespace())
                .count();
        let mut word = start..run_end;
        while !word.is_empty() && EDGE_PUNCTUATION.contains(&text[word.start]) {
            word.start += 1;
        }
        while !word.is_empty() && EDGE_PUNCTUATION.contains(&text[word.end - 1]) {
            word.end -= 1;
        }
        if !word.is_empty() {
            ranges.push(word);
        }
        start = run_end;
    }
    ranges
}

/// An output's text, with an identity for every character it ever held.
#[derive(Default)]
struct TrackedText {
    text: Vec<char>,
    ids: Vec<u32>,
    next_id: u32,
}

impl TrackedText {
    /// A replacement keeps the characters it leaves unchanged at either end, so
    /// rewriting a whole sentence to add its period moves none of its words.
    /// Anything between the first and last change counts as retyped, which
    /// can only make a word land later, never earlier.
    fn apply(&mut self, index: usize, edit: &OutputEdit) -> Result<(), EditError> {
        let replaced = self.char_range(index, &edit.replaced)?;
        let inserted: Vec<char> = edit.inserted.chars().collect();
        let removed = &self.text[replaced.clone()];
        let kept_before = removed
            .iter()
            .zip(&inserted)
            .take_while(|(old, new)| old == new)
            .count();
        let kept_after = removed[kept_before..]
            .iter()
            .rev()
            .zip(inserted[kept_before..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
        let changed = replaced.start + kept_before..replaced.end - kept_after;
        let fresh = &inserted[kept_before..inserted.len() - kept_after];
        let first_id = self.next_id;
        self.next_id += u32::try_from(fresh.len()).expect("an edit fits in u32 characters");
        self.text.splice(changed.clone(), fresh.iter().copied());
        self.ids.splice(changed, first_id..self.next_id);
        Ok(())
    }

    fn char_range(&self, index: usize, units: &Range<usize>) -> Result<Range<usize>, EditError> {
        let mut start = None;
        let mut end = None;
        let mut offset = 0;
        for position in 0..=self.text.len() {
            if offset == units.start {
                start = Some(position);
            }
            if offset == units.end {
                end = Some(position);
            }
            if let Some(c) = self.text.get(position) {
                offset += c.len_utf16();
            }
        }
        if units.start > units.end || units.end > offset {
            return Err(EditError::OutOfRange {
                index,
                replaced: units.clone(),
                length: offset,
            });
        }
        match (start, end) {
            (Some(start), Some(end)) => Ok(start..end),
            _ => Err(EditError::SplitCharacter { index }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(at_ns: u64, replaced: Range<usize>, inserted: &str) -> OutputEdit {
        OutputEdit {
            at_ns,
            replaced,
            inserted: inserted.to_owned(),
        }
    }

    fn landed(edits: &[OutputEdit], final_text: &str) -> Vec<(String, u64)> {
        landed_tokens(edits, final_text)
            .unwrap()
            .into_iter()
            .map(|token| (final_text[token.range].to_owned(), token.landed_ns))
            .collect()
    }

    fn pairs(expected: &[(&str, u64)]) -> Vec<(String, u64)> {
        expected
            .iter()
            .map(|&(word, at)| (word.to_owned(), at))
            .collect()
    }

    #[test]
    fn typing_the_next_word_or_a_period_leaves_earlier_words_alone() {
        let edits = [
            edit(10, 0..0, "go"),
            edit(20, 2..2, " now"),
            edit(30, 6..6, "."),
        ];
        assert_eq!(landed(&edits, "go now."), pairs(&[("go", 10), ("now", 20)]));
    }

    #[test]
    fn replacing_one_letter_lands_the_word_again() {
        let edits = [edit(10, 0..0, "cat"), edit(30, 0..1, "b")];
        assert_eq!(landed(&edits, "bat"), pairs(&[("bat", 30)]));
    }

    #[test]
    fn a_word_lands_when_its_boundaries_do() {
        let extended = [edit(10, 0..0, "go"), edit(30, 2..2, "ne")];
        assert_eq!(landed(&extended, "gone"), pairs(&[("gone", 30)]));

        let trimmed = [edit(10, 0..0, "gox"), edit(40, 2..3, "")];
        assert_eq!(landed(&trimmed, "go"), pairs(&[("go", 40)]));
    }

    #[test]
    fn a_replacement_keeps_its_unchanged_ends() {
        let edits = [edit(10, 0..0, "go now"), edit(50, 0..6, "go now.")];
        assert_eq!(landed(&edits, "go now."), pairs(&[("go", 10), ("now", 10)]));

        let edits = [edit(10, 0..0, "go now"), edit(50, 0..6, "go, now!")];
        assert_eq!(
            landed(&edits, "go, now!"),
            pairs(&[("go", 10), ("now", 50)])
        );
    }

    #[test]
    fn ranges_count_utf16_units() {
        let edits = [edit(10, 0..0, "👍"), edit(20, 2..2, " ok")];
        assert_eq!(landed(&edits, "👍 ok"), pairs(&[("👍", 10), ("ok", 20)]));
        assert_eq!(
            landed_tokens(&[edit(10, 0..0, "👍"), edit(20, 1..1, "x")], ""),
            Err(EditError::SplitCharacter { index: 1 })
        );
    }

    #[test]
    fn an_inconsistent_history_is_rejected() {
        assert_eq!(
            landed_tokens(&[edit(20, 0..0, "a"), edit(10, 1..1, "b")], "ab"),
            Err(EditError::OutOfOrder { index: 1 })
        );
        assert_eq!(
            landed_tokens(&[edit(10, 1..1, "a")], "a"),
            Err(EditError::OutOfRange {
                index: 0,
                replaced: 1..1,
                length: 0
            })
        );
        assert_eq!(
            landed_tokens(&[edit(10, 0..0, "a")], "b"),
            Err(EditError::FinalTextDiffers)
        );
    }
}
