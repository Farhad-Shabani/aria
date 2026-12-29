//! What a stream heard that its text may be missing. A stream in doubt never
//! ends as if its text were complete. Whether later speech still goes out is
//! the caller's choice.

use std::ops::Range;

use super::super::layer::{Content, remainder_after};
use super::{Opening, SpokenParts, TranscriptSegment, Word, segment_of, without_closing_mark};

#[derive(Default)]
pub(super) struct Doubt {
    lost: Vec<Lost>,
    contradicted: Vec<Contradicted>,
    delivers_later_speech: bool,
}

/// Words one decode heard and a later one left out.
struct Lost {
    words: Vec<Word>,
    settled_by: SettledBy,
    /// Later words went out without them, so they can't be put back in place.
    is_sealed: bool,
}

/// What a later decode must hear for lost words not to matter.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SettledBy {
    /// Any words over their audio: they were misheard.
    Audio,
    /// The same words, or as many digits and letters in their place: one can
    /// vanish from audio that the words around it still cover.
    Spelling,
}

/// A joined word that a decode read over delivered words and speech after them.
struct Contradicted {
    /// The delivered words it covers, then those that went out later over the
    /// rest of its audio.
    typed: Vec<Word>,
    /// How many of `typed` had gone out when it was read.
    typed_before: usize,
    /// The latest one that says at least as much as the one kept before it.
    reading: Word,
    rest: JoinedRest,
    /// Where each such reading ended, if past `typed_before`.
    ends: Vec<u64>,
    /// The last decode heard the typed words again, and what follows them.
    is_answered: bool,
    /// Words went out from past the reading while some of it was missing.
    is_sealed: bool,
}

/// What became of the part of a joined word past the typed words.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinedRest {
    /// The reading says the typed words again, so its rest only has to go out.
    Owed,
    /// It waits to go out too, but the typed part may be wrong: it splits a
    /// number or a spelled name, or two readings of it differ.
    Unsure,
    /// It stays out of the text.
    LeftOut,
}

impl Contradicted {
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

    /// Only whether its rest goes out is open.
    fn only_owes_delivery(&self) -> bool {
        self.rest == JoinedRest::Owed && !self.is_sealed
    }

    /// `word` went out.
    fn pass(&mut self, word: &Word, middle: u64) {
        if self.is_sealed || middle < end_of(&self.typed) {
            return;
        }
        if middle < self.through() {
            self.typed.push(word.clone());
        } else {
            self.is_sealed = !self.is_accounted_for(&self.typed[self.typed_before..]);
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
    pub(super) fn deliver_later_speech(&mut self) {
        self.delivers_later_speech = true;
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
        let lost = self.lost.iter().map(|lost| start_of(&lost.words));
        let contradicted = self
            .contradicted
            .iter()
            .filter(|held| !held.only_owes_delivery());
        lost.chain(contradicted.map(|held| end_of(&held.typed)))
            .min()
    }

    /// A decode left out `words`. Where later speech goes out, an ordinary word
    /// is corrected like any other: only a number or a code shows whether
    /// something is missing.
    pub(super) fn lose(&mut self, words: &[Word], settled_by: SettledBy) {
        if !self.withholds() && !words.iter().any(tells_what_is_missing) {
            return;
        }
        let is_known = |lost: &Lost| {
            lost.words.len() == words.len()
                && lost
                    .words
                    .iter()
                    .zip(words)
                    .all(|(old, new)| old.text == new.text && old.span == new.span)
        };
        if !self.lost.iter().any(is_known) {
            self.lost.push(Lost {
                words: words.to_vec(),
                settled_by,
                is_sealed: false,
            });
        }
    }

    /// `typed` are the delivered words that `reading` covers.
    pub(super) fn contradict(&mut self, reading: &Word, typed: &[Word], rest: JoinedRest) {
        let shares_audio = |held: &&mut Contradicted| {
            held.typed
                .iter()
                .any(|old| typed.iter().any(|word| old.shares_audio(word)))
        };
        if let Some(held) = self.contradicted.iter_mut().find(shares_audio) {
            // Two readings that differ leave the typed words in question.
            let goes_on = written(&reading.text).starts_with(&written(&held.reading.text));
            held.rest = match rest {
                JoinedRest::Owed if held.rest != JoinedRest::Owed || !goes_on => JoinedRest::Unsure,
                rest => rest,
            };
            let content = |word: &Word| Content::of([word.text.as_str()]);
            if content(reading).holds(&content(&held.reading)) {
                held.reading = reading.clone();
            }
            held.is_answered = false;
            held.add(reading, rest);
            return;
        }
        let mut held = Contradicted {
            typed: typed.to_vec(),
            typed_before: typed.len(),
            reading: reading.clone(),
            rest,
            ends: Vec::new(),
            is_answered: false,
            is_sealed: false,
        };
        held.add(reading, rest);
        self.contradicted.push(held);
    }

    /// Drops what `delivered` leaves nothing out of. Where a doubt holds speech
    /// back, only the same spelling will do.
    pub(super) fn drop_typed(&mut self, delivered: &[Word]) {
        if self.withholds() {
            self.contradicted.retain(|held| {
                !(held.is_typed() && held.is_accounted_for(&held.typed[held.typed_before..]))
            });
            return;
        }
        self.contradicted.retain(|held| {
            let reading = std::slice::from_ref(&held.reading);
            let over = around(delivered, reading, |word| held.reading.covers(word));
            !(held.is_typed() || content_of(over).holds(&content_of(reading)))
        });
        self.lost.retain(|lost| {
            lost.settled_by != SettledBy::Spelling || !says_as_much(delivered, &lost.words)
        });
    }

    /// Compares `words` with the typed text in doubt: one decode as it was
    /// read, since splitting a join makes the typed words look heard again.
    pub(super) fn answer(&mut self, words: &[Word]) {
        for held in &mut self.contradicted {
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
        let withholds = self.withholds();
        self.contradicted
            .retain(|held| held.is_sealed || !held.is_answered);
        self.lost.retain(|lost| {
            let is_settled = match lost.settled_by {
                SettledBy::Audio if lost.words.iter().all(|word| word.span.is_some()) => {
                    is_heard(&(start_of(&lost.words)..end_of(&lost.words)), fresh)
                }
                _ => {
                    said_again(&lost.words, fresh).is_some()
                        || !withholds && says_as_much(fresh, &lost.words)
                }
            };
            lost.is_sealed || !is_settled
        });
    }

    /// `delivered` went out, in order.
    pub(super) fn pass(&mut self, delivered: &[Word]) {
        self.drop_replaced(delivered);
        for word in delivered {
            let middle = word.span.as_ref().map_or(u64::MAX, middle_of);
            for lost in &mut self.lost {
                // A word before the loss can end late, but not lie mostly past it.
                lost.is_sealed |= middle >= start_of(&lost.words);
            }
            for held in &mut self.contradicted {
                held.pass(word, middle);
            }
        }
    }

    /// Drops the lost words that `delivered` replaces: it covers their audio and
    /// says as much. One short word over two of them leaves one out.
    fn drop_replaced(&mut self, delivered: &[Word]) {
        let is_replaced = |lost: &Lost| {
            let span = start_of(&lost.words)..end_of(&lost.words);
            lost.settled_by == SettledBy::Audio && !span.is_empty() && is_heard(&span, delivered)
        };
        let replaced = || self.lost.iter().filter(|lost| is_replaced(lost));
        let over = delivered.iter().filter(|word| {
            let mut replaced = replaced().flat_map(|lost| &lost.words);
            replaced.any(|old| word.covers(old) || old.covers(word))
        });
        if content_of(over).holds(&content_of(replaced().flat_map(|lost| &lost.words))) {
            self.lost.retain(|lost| !is_replaced(lost));
        }
    }

    /// Where the readings kept out of the text end. Decoding their audio on
    /// its own would bring them back as new words.
    pub(super) fn read_through(&self) -> Option<u64> {
        let kept_out = self
            .contradicted
            .iter()
            .filter(|held| !held.only_owes_delivery());
        kept_out
            .map(|held| {
                held.through()
                    .max(end_of(std::slice::from_ref(&held.reading)))
            })
            .max()
    }

    pub(super) fn is_none(&self) -> bool {
        self.lost.is_empty() && self.contradicted.is_empty()
    }

    /// Whether hearing the audio after `from` again could settle a doubt.
    pub(super) fn can_settle_after(&self, from: u64) -> bool {
        let lost = self.lost.iter().filter(|lost| !lost.is_sealed);
        let contradicted = self.contradicted.iter().filter(|held| !held.is_sealed);
        lost.map(|lost| end_of(&lost.words))
            .chain(contradicted.map(|held| end_of(&held.typed)))
            .any(|end| end > from)
    }

    /// What was heard and never went out: the readings that contradict what
    /// did, and the words still `withheld`.
    pub(super) fn review(&self, withheld: &[Word]) -> Option<TranscriptSegment> {
        let readings = self.contradicted.iter().map(|held| &held.reading);
        let is_read = |word: &&Word| readings.clone().any(|reading| reading.covers(word));
        let heard: Vec<_> = readings
            .clone()
            .chain(withheld.iter().filter(|word| !is_read(word)))
            .cloned()
            .collect();
        segment_of(&heard).or_else(|| segment_of(&self.lost.first()?.words))
    }
}

fn start_of(words: &[Word]) -> u64 {
    let span = words.first().and_then(|word| word.span.as_ref());
    span.map_or(0, |span| span.start)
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
    let (left, right) = (start_of(left)..end_of(left), start_of(right)..end_of(right));
    left.contains(&middle_of(&right)) || right.contains(&middle_of(&left))
}

/// Whether `said` has at least as much over the audio of `words`, a number or a
/// code. They may differ, but nothing looks left out.
pub(super) fn says_as_much(said: &[Word], words: &[Word]) -> bool {
    // A number typed before them can't make up for them.
    let from = said.iter().position(|word| {
        let middle = word.span.as_ref().map(middle_of);
        middle.is_some_and(|middle| middle >= start_of(words))
    });
    let said = &said[from.unwrap_or(said.len())..];
    let is_over = |word: &Word| {
        is_piece(word) && words.iter().any(|old| word.covers(old) || old.covers(word))
    };
    content_of(around(said, words, is_over)).holds(&content_of(words))
}

/// The words of `said` over the audio of `heard`. A number typed in pieces can
/// also start a little before it, or go on a little after.
fn around<'a>(said: &'a [Word], heard: &[Word], is_over: impl Fn(&Word) -> bool) -> &'a [Word] {
    let Some(first) = said.iter().position(&is_over) else {
        return &[];
    };
    let last = said.iter().rposition(&is_over).unwrap_or(first);
    if !heard.iter().any(is_numeric) {
        return &said[first..=last];
    }
    let before = said[..first].iter().rev();
    let before = before.take_while(|word| is_numeric(word) && word.shares_audio(&heard[0]));
    let after = said[last + 1..].iter().take_while(|word| is_numeric(word));
    &said[first - before.count()..=last + after.count()]
}

pub(super) fn content_of<'a>(words: impl IntoIterator<Item = &'a Word>) -> Content {
    Content::of(words.into_iter().map(|word| word.text.as_str()))
}

fn tells_what_is_missing(word: &Word) -> bool {
    let text = without_closing_mark(&word.text);
    // One capital can be an ordinary word, as "I" is.
    is_piece(word) && (is_numeric(word) || text.chars().nth(1).is_some())
}

/// Whether `word` can be part of a number or a code that is typed in pieces.
fn is_piece(word: &Word) -> bool {
    let text = without_closing_mark(&word.text);
    is_numeric(word) || word.holds_digit_or_symbol() || text.chars().all(char::is_uppercase)
}

/// Whether `word` has a digit, or names a number or a symbol.
fn is_numeric(word: &Word) -> bool {
    let text = without_closing_mark(&word.text);
    text.contains(|c: char| c.is_ascii_digit()) || SpokenParts::of(text).is_number_or_symbol()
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
pub(super) fn is_heard<'a>(span: &Range<u64>, words: impl IntoIterator<Item = &'a Word>) -> bool {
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
