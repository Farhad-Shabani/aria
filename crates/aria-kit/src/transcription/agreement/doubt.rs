//! What a stream heard that its text may be missing, where later speech waits
//! until that settles. A stream whose later speech goes on is never in doubt.

use std::ops::Range;

use super::super::layer::remainder_after;
use super::{Opening, TranscriptSegment, Word, segment_of, without_closing_mark};

#[derive(Default)]
pub(super) struct Doubt {
    lost: Vec<Lost>,
    joined: Vec<JoinedReading>,
    delivers_later_speech: bool,
}

/// A word one decode heard and a later one left out.
struct Lost {
    word: Word,
    settled_by: SettledBy,
}

/// What a later decode must hear for a lost word not to matter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettledBy {
    /// Any words over its audio: it was misheard.
    Audio,
    /// The same word: it can vanish from audio that the words around it still
    /// cover.
    Spelling,
}

/// A joined word that a decode read over delivered words and speech after them.
struct JoinedReading {
    /// The delivered words it covers, then those that went out later over the
    /// rest of its audio.
    typed: Vec<Word>,
    /// How many of `typed` had gone out when it was read.
    typed_before: usize,
    /// The latest one.
    reading: Word,
    rest: JoinedRest,
    /// Where each such reading ended, if past `typed_before`.
    ends: Vec<u64>,
    /// The last decode heard the typed words again, and what follows them.
    is_answered: bool,
}

/// What became of the part of a joined word past the typed words.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinedRest {
    /// The reading says the typed words again, so its rest only has to go out.
    Owed,
    /// It waits to go out too, but the typed part may be wrong: it splits a
    /// number or a spelled name.
    Unsure,
    /// It stays out of the text.
    LeftOut,
}

impl JoinedReading {
    fn typed_through(&self) -> u64 {
        end_of(&self.typed[..self.typed_before])
    }

    fn add(&mut self, reading: &Word, rest: JoinedRest) {
        let end = end_of(std::slice::from_ref(reading));
        // A reading kept out may only run long.
        let slack = match rest {
            JoinedRest::LeftOut => Word::DRIFT,
            JoinedRest::Owed | JoinedRest::Unsure => 0,
        };
        if end > self.typed_through() + slack && !self.ends.contains(&end) {
            self.ends.push(end);
        }
    }

    /// Whether `words` account for what every reading covers past the words
    /// typed before it.
    fn is_accounted_for(&self, words: &[Word]) -> bool {
        let from = self.typed_through();
        self.ends.iter().all(|&end| is_heard(&(from..end), words))
    }

    fn through(&self) -> u64 {
        self.ends.iter().copied().max().unwrap_or(0)
    }

    /// `word` went out.
    fn pass(&mut self, word: &Word, middle: u64) {
        if (end_of(&self.typed)..self.through()).contains(&middle) {
            self.typed.push(word.clone());
        }
    }

    /// Whether the typed words spell the reading.
    fn is_typed(&self) -> bool {
        let typed: Vec<_> = self
            .typed
            .iter()
            .map(|word| without_closing_mark(&word.text))
            .collect();
        // "dash" typed from `double-dash` is the word, though it can also say
        // the mark.
        written(&typed.concat()) == written(&self.reading.text)
            || remainder_after(&self.reading.text, &typed).is_some_and(|rest| rest.text.is_empty())
    }
}

impl Doubt {
    /// Lets later speech go out, and forgets what held it back.
    pub(super) fn deliver_later_speech(&mut self) {
        *self = Self {
            delivers_later_speech: true,
            ..Self::default()
        };
    }

    /// Whether later speech waits for a doubt to settle.
    pub(super) fn withholds(&self) -> bool {
        !self.delivers_later_speech
    }

    /// Where the speech starts that has to wait for this doubt to settle.
    pub(super) fn withheld_from(&self) -> Option<u64> {
        if !self.withholds() {
            return None;
        }
        let lost = self
            .lost
            .iter()
            .map(|lost| lost.word.span.as_ref().map_or(0, |span| span.start));
        let joined = self
            .joined
            .iter()
            .filter(|held| held.rest != JoinedRest::Owed);
        lost.chain(joined.map(|held| end_of(&held.typed))).min()
    }

    /// A later decode left out `word`.
    pub(super) fn lose(&mut self, word: &Word, settled_by: SettledBy) {
        if self.delivers_later_speech {
            return;
        }
        let is_known = |lost: &Lost| lost.word.text == word.text && lost.word.span == word.span;
        if !self.lost.iter().any(is_known) {
            self.lost.push(Lost {
                word: word.clone(),
                settled_by,
            });
        }
    }

    /// `typed` are the delivered words that `reading` covers.
    pub(super) fn join(&mut self, reading: &Word, typed: &[Word], rest: JoinedRest) {
        if self.delivers_later_speech {
            return;
        }
        let shares_audio = |held: &&mut JoinedReading| {
            held.typed
                .iter()
                .any(|old| typed.iter().any(|word| old.shares_audio(word)))
        };
        if let Some(held) = self.joined.iter_mut().find(shares_audio) {
            // Its own rest can't settle an earlier reading that stayed out.
            if held.rest == JoinedRest::Owed || rest != JoinedRest::Owed {
                held.rest = rest;
            }
            held.reading = reading.clone();
            held.is_answered = false;
            held.add(reading, rest);
            self.drop_typed();
            return;
        }
        let mut held = JoinedReading {
            typed: typed.to_vec(),
            typed_before: typed.len(),
            reading: reading.clone(),
            rest,
            ends: Vec::new(),
            is_answered: false,
        };
        held.add(reading, rest);
        self.joined.push(held);
        self.drop_typed();
    }

    /// Drops the readings that the delivered words spell.
    fn drop_typed(&mut self) {
        self.joined.retain(|held| {
            !(held.is_typed() && held.is_accounted_for(&held.typed[held.typed_before..]))
        });
    }

    /// Compares `words` with the typed text in doubt: one decode as it was
    /// read, since splitting a join makes the typed words look heard again.
    pub(super) fn answer(&mut self, words: &[Word]) {
        for held in &mut self.joined {
            let all = said_again(&held.typed, words);
            let before = match held.typed_before {
                before if before == held.typed.len() => all,
                before => said_again(&held.typed[..before], words),
            };
            held.is_answered =
                all.is_some() && before.is_some_and(|from| held.is_accounted_for(&words[from..]));
        }
    }

    /// Drops what an accepted decode settles. `fresh` is what it says past the
    /// delivered words, without any it was given back: a repeat of those can
    /// stretch over a lost word.
    pub(super) fn settle(&mut self, fresh: &[Word]) {
        self.joined.retain(|held| !held.is_answered);
        self.lost
            .retain(|lost| match (lost.settled_by, &lost.word.span) {
                (SettledBy::Audio, Some(span)) => !is_heard(span, fresh),
                _ => said_again(std::slice::from_ref(&lost.word), fresh).is_none(),
            });
    }

    /// `delivered` went out, in order.
    pub(super) fn pass(&mut self, delivered: &[Word]) {
        for word in delivered {
            let middle = word.span.as_ref().map_or(u64::MAX, middle_of);
            for held in &mut self.joined {
                held.pass(word, middle);
            }
        }
        self.drop_typed();
    }

    pub(super) fn is_settled(&self) -> bool {
        self.lost.is_empty() && self.joined.is_empty()
    }

    /// What was heard and never went out: the readings that contradict what
    /// did, and the words still `withheld`.
    pub(super) fn review(&self, withheld: &[Word]) -> Option<TranscriptSegment> {
        let readings = self.joined.iter().map(|held| &held.reading);
        let is_read = |word: &&Word| readings.clone().any(|reading| reading.covers(word));
        let heard: Vec<_> = readings
            .clone()
            .chain(withheld.iter().filter(|word| !is_read(word)))
            .cloned()
            .collect();
        segment_of(&heard).or_else(|| segment_of(std::slice::from_ref(&self.lost.first()?.word)))
    }
}

/// Which waiting words `said` doesn't repeat, and what has to be heard for them
/// not to matter. A repeated word that only stretches over them is no
/// replacement.
pub(super) fn left_out(
    waiting: &[Word],
    said: &[Word],
) -> impl Iterator<Item = (usize, SettledBy)> {
    let row_of = |new: &Word| {
        waiting
            .iter()
            .rposition(|old| old.says_same(new) && old.shares_audio(new))
    };
    let rows: Vec<_> = said.iter().map(row_of).collect();
    let last = rows.iter().copied().max().flatten();
    waiting.iter().enumerate().filter_map(move |(row, word)| {
        if rows.contains(&Some(row)) {
            return None;
        }
        let changed = said.iter().zip(&rows).filter(|(_, row)| row.is_none());
        let is_replaced = word
            .span
            .as_ref()
            .is_some_and(|span| is_heard(span, changed.map(|(new, _)| new)));
        // The decode may not have reached the last ones yet.
        let settled_by = if is_replaced || last <= Some(row) {
            SettledBy::Audio
        } else {
            SettledBy::Spelling
        };
        Some((row, settled_by))
    })
}

fn end_of(words: &[Word]) -> u64 {
    let span = words.last().and_then(|word| word.span.as_ref());
    span.map_or(0, |span| span.end)
}

/// Where `decode` has said all of `expected` again over the same audio,
/// however it is spelled.
fn said_again(expected: &[Word], decode: &[Word]) -> Option<usize> {
    (0..decode.len()).find_map(|from| {
        if expected
            .iter()
            .all(|old| old.lies_apart_from(&decode[from]))
        {
            return None;
        }
        let opening = Opening::of(expected, false, &[], &decode[from..], None);
        let said = &decode[from..from + opening.words];
        (opening.first_said == Some(0)
            && opening.revised == 0
            && opening.missing == 0
            && lie_together(expected, said))
        .then_some(from + opening.words)
    })
}

/// Whether the middle of either run lies in the other, so a neighbor said the
/// same way doesn't count.
fn lie_together(left: &[Word], right: &[Word]) -> bool {
    let span_of = |words: &[Word]| {
        let (first, last) = (words.first()?, words.last()?);
        Some(first.span.as_ref()?.start..last.span.as_ref()?.end)
    };
    let (Some(left), Some(right)) = (span_of(left), span_of(right)) else {
        return false;
    };
    left.contains(&middle_of(&right)) || right.contains(&middle_of(&left))
}

/// `text` without what only groups it.
fn written(text: &str) -> String {
    let text = without_closing_mark(text);
    let kept = text
        .char_indices()
        .filter(|&(at, c)| c != ',' && (c != '-' || at == 0));
    kept.flat_map(|(_, c)| c.to_lowercase()).collect()
}

fn middle_of(span: &Range<u64>) -> u64 {
    u64::midpoint(span.start, span.end)
}

/// Whether `words` account for the audio in `span`: one covers it, or words
/// centered in it reach both of its halves.
fn is_heard<'a>(span: &Range<u64>, words: impl IntoIterator<Item = &'a Word>) -> bool {
    let middle = middle_of(span);
    let (mut before, mut after) = (false, false);
    words
        .into_iter()
        .filter_map(|word| word.span.as_ref())
        .any(|at| {
            if at.start <= span.start && at.end >= span.end {
                return true;
            }
            if span.contains(&middle_of(at)) {
                before |= at.start <= middle;
                after |= at.end > middle;
            }
            before && after
        })
}
