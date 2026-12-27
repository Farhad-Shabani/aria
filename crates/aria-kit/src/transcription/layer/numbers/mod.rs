mod clock;
mod date;
mod grammar;
mod spoken;
mod unit;

pub(in crate::transcription) use spoken::{
    SpokenWords, WrittenNumber, continues_written_number, is_number_prefix, open_number_start,
    split_number_start, trailing_number_start,
};

use std::borrow::Cow;
use std::ops::Range;

use self::clock::{Form, Meridiem};
use self::date::Month;
use self::grammar::{Number, Spoken};
use self::unit::Unit;
use super::built_in_words;
use super::claim::{self, Claimed, Parts, Word};
use super::known_names::{self, KnownName, is_known_name, may_open_a_version, opens_a_known_name};
use super::letter_words::{is_capital, is_spelled_letter};
use super::number_words::{
    Next, compound_ordinal, continues, ends_on_hundred_or_scale, is_digit, is_number_word, is_oh,
    is_ordinal, ordinal_value,
};
use super::symbol_words::{MAX_NAME_WORDS, is_symbol, leading_name};
use super::vocabulary::{VocabularyMatcher, built_in};

pub(in crate::transcription) fn retains_meridiem_period(text: &str, next: Option<&str>) -> bool {
    text.strip_suffix('.')
        .and_then(Meridiem::parse)
        .is_some_and(|(_, form)| form == Form::Dotted && !form.drops_period(next))
}

impl Form {
    fn drops_period(self, next: Option<&str>) -> bool {
        self == Self::Dotted
            && next
                .and_then(|word| word.chars().find(|c| c.is_alphanumeric()))
                .is_some_and(char::is_lowercase)
    }
}

pub(super) fn claim_written_names(
    text: &str,
    vocabulary: &VocabularyMatcher,
    phrases: &[Range<usize>],
    claimed: &mut Claimed<'_>,
) {
    let candidate = |word: &Word<'_>| {
        word.claim.is_none()
            && opens_a_known_name(
                text[word.span.clone()].trim_start_matches(|c: char| !c.is_alphanumeric()),
            )
    };
    let Some(first) = claimed.words().iter().position(candidate) else {
        return;
    };
    let words = claimed.take_words();
    let scan = Scan::new(text, &words, vocabulary, phrases, false);
    let mut from = 0;
    for index in first..words.len() {
        if !scan.opens_a_known_name(index) {
            continue;
        }
        let start = words[index].span.start;
        if index + 1 == words.len() {
            if scan.ends_bare() {
                claimed.defer_at(start);
            }
            break;
        }
        let Some(digits) = scan.following(index) else {
            continue;
        };
        if !is_in_digits(digits) || scan.written_unit_to(index + 1).is_some() {
            continue;
        }
        match scan.name_at(index, NameNumber::Digits(digits)) {
            Name::Known { typed, .. } => {
                if typed.end == words.len() && scan.ends_bare() {
                    claimed.defer_at(start);
                }
                claimed.extend(words[from..index].iter().cloned());
                let span = start..words[typed.end - 1].span.end;
                claimed.push(Word::claimed(span, Cow::Owned(typed.text)));
                from = typed.end;
            }
            Name::MayJoin => claimed.defer_at(start),
            Name::Apart => {}
        }
    }
    claimed.extend(words.into_iter().skip(from));
}

/// Claims each run of number words that has one clear written form as
/// digits: "two point five" → `2.5`, "twenty fifteen" → `2015`, "nine five
/// five" → `955`, "two point four point zero" → `2.4.0`. Other runs stay
/// words and are kept whole, so a stream never cuts inside them: "nine
/// fifty five", "twenty second".
///
/// Digits the recognizer wrote stay as written, kept whole with what they
/// measure: "4 dollars", "7 PM", "2 million".
///
/// A time needs its meridiem after it, "nine fifty five pm" → `9:55 PM`,
/// and a date its month before it, "March fifth" → `March 5`. A capital
/// said alone joins the number after it where the two make a name, "P
/// zero" → `P0` and "V two point four" → `v2.4`. A technical unit lets a
/// lone digit word count it, "five gigabytes" → `5 gigabytes`.
///
/// Where a spoken symbol joins two words that both have a joined form
/// (`Word::joined`), each types that form:
///
/// - a number typed in digits, unless a unit follows: `20.5` in "twenty
///   dot five"
/// - a lone digit word, which stays a word in prose: `2.5` in "two dot
///   five", but "no one knows"
/// - a run with no written form, read like the words after "point": `3.14`
///   in "three dot one four", with "o" or "oh" as a zero
/// - digits already written: `30.100` in "30 dot one zero zero"
///
/// A number the text ends on is deferred while more speech may go on with
/// it: more number words, a "point" or "and" it ends on, cents after its
/// dollars, or a day and year after a month.
pub(super) fn claim(
    text: &str,
    vocabulary: &VocabularyMatcher,
    phrases: &[Range<usize>],
    claimed: &mut Claimed<'_>,
    after_typed_symbol: bool,
) -> bool {
    let words = claimed.take_words();
    let scan = Scan::new(text, &words, vocabulary, phrases, after_typed_symbol);
    let mut index = 0;
    while index < words.len() {
        let whole = |end: usize| words[index].span.start..words[end - 1].span.end;
        if let Some(month) = scan.heard(index).and_then(Month::parse) {
            if scan.day_may_follow(index) {
                claimed.defer_at(words[index].span.start);
            }
            if let Some(date) = scan.date(month, index) {
                claimed.push(Word::claimed(whole(date.end), Cow::Owned(date.text)));
                index = date.end;
                continue;
            }
        }
        if scan.opens_a_known_name(index) {
            let name = scan
                .number_after_capital(index)
                .map_or(Name::Apart, |written| {
                    scan.name_at(index, NameNumber::English(written))
                });
            if scan.ends_bare() && scan.may_go_on_after_capital(index, &name) {
                claimed.defer_at(words[index].span.start);
            }
            match name {
                Name::Known { typed, name } => {
                    // Typed as said, "V 13" joins a symbol as its number does.
                    let joined = (!name.names_alone()).then(|| name.number().to_owned());
                    claimed.push(Word {
                        joined: joined.map(Cow::Owned),
                        known_name: Some(name),
                        ..Word::claimed(whole(typed.end), Cow::Owned(typed.text))
                    });
                    index = typed.end;
                    continue;
                }
                Name::MayJoin => claimed.defer_at(words[index].span.start),
                Name::Apart => {}
            }
        }
        let Some(run) = scan.run_from(index) else {
            if let Some(end) = scan.written_measured_to(index) {
                claimed.keep_whole(whole(end));
            }
            claimed.push(written_in_digits(text, words[index].clone()));
            index += 1;
            continue;
        };
        if scan.ends_bare() && scan.takes_to(index) == Some(words.len()) {
            claimed.defer_at(words[index].span.start);
        }
        match scan.spelling(&run) {
            Spelling::Written { written, joins } => {
                claimed.push(Word {
                    joined: joins.then(|| Cow::Owned(written.text.clone())),
                    ..Word::claimed(whole(written.end), Cow::Owned(written.text))
                });
                index = written.end;
            }
            Spelling::LoneDigit { digit } => {
                if let Some(end) = scan.spoken_measured_to(&run) {
                    claimed.keep_whole(whole(end));
                }
                claimed.push(Word {
                    joined: Some(Cow::Owned(digit)),
                    ..words[index].clone()
                });
                index = run.end;
            }
            Spelling::Joinable { digits } => {
                claimed.keep_whole(whole(run.end));
                claimed.push(Word {
                    joined: Some(Cow::Owned(digits)),
                    ..Word::plain(whole(run.end))
                });
                index = run.end;
            }
            Spelling::Words { end } => {
                claimed.keep_whole(whole(end));
                claimed.extend(words[run.clone()].iter().cloned());
                index = run.end;
            }
        }
    }
    scan.ends_bare() && scan.ends_a_symbol_name(words.len() - 1)
}

/// `word` with itself as its joined form when it is written in digits.
fn written_in_digits<'a>(text: &str, word: Word<'a>) -> Word<'a> {
    let typed = word.typed(text);
    if word.joined.is_some() || !is_in_digits(typed) {
        return word;
    }
    let joined = Some(Cow::Owned(typed.to_owned()));
    Word { joined, ..word }
}

/// Whether `typed` is a number the recognizer wrote, symbols inside it
/// included: `2026`, `2.4.0`.
fn is_in_digits(typed: &str) -> bool {
    typed.starts_with(|c: char| c.is_ascii_digit())
        && typed.ends_with(|c: char| c.is_ascii_digit())
        && typed.chars().all(|c| c.is_ascii_digit() || is_symbol(c))
}

/// A number as typed, and the word just past the ones that went into it.
struct Written {
    end: usize,
    text: String,
}

enum NameNumber<'a> {
    Digits(&'a str),
    English(Written),
}

enum Name {
    /// A capital and number the symbols step may still type apart, typed
    /// as a name, `P0`, or as said, `V 13`, where only a version joined on
    /// names it: `v13.5`.
    Known {
        typed: Written,
        name: KnownName,
    },
    /// A name only if the capitals the text ends on go on to spell an
    /// acronym: "V two A" before "P I".
    MayJoin,
    Apart,
}

/// How a run of number words types.
enum Spelling {
    /// As digits. `joins` when a spoken symbol may join it: not a count of
    /// money or percent, nor a time.
    Written { written: Written, joins: bool },
    /// As the word, though a spoken symbol joining it to another number
    /// types the digit: "one" alone, `1.2` in "one dot two".
    LoneDigit { digit: String },
    /// As words, though a spoken symbol joining them to a number types
    /// `digits`: `3.14` in "three dot one four".
    Joinable { digits: String },
    /// As words, kept whole up to `end`: "twenty second", "thirteen thirty
    /// pm".
    Words { end: usize },
}

/// A segment's words, read for the numbers in them.
struct Scan<'t, 'w, 'a> {
    text: &'t str,
    words: &'w [Word<'a>],
    /// `None` for a word an earlier step claimed: no number takes it.
    parts: Vec<Option<Parts<'t>>>,
    vocabulary: &'w VocabularyMatcher,
    /// The bytes of each dictionary phrase said whole, whose words stay as
    /// said.
    phrases: &'w [Range<usize>],
    after_typed_symbol: bool,
}

impl<'t, 'w, 'a> Scan<'t, 'w, 'a> {
    fn new(
        text: &'t str,
        words: &'w [Word<'a>],
        vocabulary: &'w VocabularyMatcher,
        phrases: &'w [Range<usize>],
        after_typed_symbol: bool,
    ) -> Self {
        Self {
            text,
            words,
            parts: claim::unclaimed_parts(text, words),
            vocabulary,
            phrases,
            after_typed_symbol,
        }
    }

    /// Whether the text ends on a word no step claimed, with no punctuation
    /// after it: only then may more speech go on with a number there.
    fn ends_bare(&self) -> bool {
        claim::ends_bare(&self.parts)
    }

    fn part(&self, index: usize) -> Option<&Parts<'t>> {
        self.parts.get(index)?.as_ref()
    }

    /// The word at `index`, in lowercase, when no earlier step claimed it.
    fn word(&self, index: usize) -> Option<&str> {
        self.part(index).map(|part| part.core.as_str())
    }

    /// The word at `index` as heard, in its case and without its
    /// punctuation, when no earlier step claimed it.
    fn heard(&self, index: usize) -> Option<&'t str> {
        let part = self.part(index)?;
        let span = &self.words[index].span;
        Some(&self.text[span.start + part.lead.len()..span.end - part.trail.len()])
    }

    /// The word after `index`, when it reads on from it: neither claimed,
    /// with only spaces between and no punctuation on either side.
    fn following(&self, index: usize) -> Option<&str> {
        let next = self.next_part(index)?;
        next.lead.is_empty().then_some(next.core.as_str())
    }

    fn next_part(&self, index: usize) -> Option<&Parts<'t>> {
        let (word, next) = (self.part(index)?, self.part(index + 1)?);
        let between = &self.text[self.words[index].span.end..self.words[index + 1].span.start];
        let reads_on = word.trail.is_empty()
            && !between.is_empty()
            && !between.contains(|c: char| c == '\n' || !c.is_whitespace());
        reads_on.then_some(next)
    }

    fn overlaps_phrase(&self, first: usize, last: usize) -> bool {
        let over = self.words[first].span.start..self.words[last].span.end;
        self.phrases
            .iter()
            .any(|phrase| phrase.start < over.end && over.start < phrase.end)
    }

    /// What comes after the word at `index`.
    fn next_after(&self, index: usize) -> Next<'_> {
        match self.following(index) {
            Some(word) => Next::Word(word),
            None if index + 1 == self.words.len() && self.ends_bare() => Next::End,
            None => Next::Stop,
        }
    }

    /// Whether the word at `index` is a capital said alone: "P" in "P
    /// zero". Not one that ends letters said one by one, as in "T P zero",
    /// nor a word, as "A" or "I" is.
    fn is_lone_capital(&self, index: usize) -> bool {
        let after_a_letter = index.checked_sub(1).is_some_and(|before| {
            let heard = || {
                self.following(before)?;
                self.heard(before)
            };
            heard().is_some_and(is_spelled_letter) || self.reads_on_from_typed_letter(index)
        });
        !after_a_letter && self.heard(index).is_some_and(is_spelled_letter)
    }

    /// Whether the word at `index` reads on from a capital typed before it.
    /// A stream may cut between letters said one by one: "C" after a typed
    /// `E` in "T E", then "C two".
    fn reads_on_from_typed_letter(&self, index: usize) -> bool {
        let Some(before) = index.checked_sub(1).map(|before| &self.words[before]) else {
            return false;
        };
        let between = &self.text[before.span.end..self.words[index].span.start];
        before.claim.is_some()
            && is_spelled_letter(before.typed(self.text))
            && self.part(index).is_some_and(|part| part.lead.is_empty())
            && !between.contains('\n')
    }

    fn opens_a_known_name(&self, index: usize) -> bool {
        self.is_lone_capital(index) && self.heard(index).is_some_and(opens_a_known_name)
    }

    /// More speech may give the capital at `index` its number. It may go on
    /// with a number that makes a `name` now, as "hundred" does after "P
    /// four" and a unit after "P 4". And "point" may make a version of any
    /// number said after "V". No more speech makes a name of "Q 23".
    fn may_go_on_after_capital(&self, index: usize, name: &Name) -> bool {
        let last = self.words.len() - 1;
        if index == last {
            return true;
        }
        let after = index + 1;
        let said = self.following(index).is_some() && self.takes_to(after) == Some(last + 1);
        match name {
            Name::Known { typed, .. } => said || typed.end == last + 1,
            Name::MayJoin | Name::Apart => said && self.heard(index) == Some("V"),
        }
    }

    /// Only a known name joins. Any other letter and number stay apart,
    /// since plain talk says them too: "plan B three times".
    ///
    /// The two read across one space, as the spoken form of a dictionary
    /// word does. So a word the dictionary lists is typed its way first.
    fn name_at(&self, index: usize, input: NameNumber<'_>) -> Name {
        let (end, written) = match &input {
            NameNumber::Digits(digits) => (index + 2, *digits),
            NameNumber::English(written) => (written.end, written.text.as_str()),
        };
        let last = end - 1;
        let trail = self.part(last).map_or("", |part| part.trail);
        let number = written.strip_suffix(trail).unwrap_or(written);
        let one_space_apart = (index..last)
            .all(|at| &self.text[self.words[at].span.end..self.words[at + 1].span.start] == " ");
        let letter = self.heard(index).unwrap_or_default();
        let known = is_known_name(letter, number);
        let version =
            || matches!(input, NameNumber::English(_)) && may_open_a_version(letter, number);
        if !(known || version()) || !one_space_apart || self.overlaps_phrase(index, last) {
            return Name::Apart;
        }
        let spells_on =
            |at: usize| self.following(at - 1).is_some() && self.heard(at).is_some_and(is_capital);
        if spells_on(end) && self.heard(end) != Some("I") {
            let to_the_end = self.ends_bare() && (end..self.words.len()).all(spells_on);
            return match to_the_end && known {
                true => Name::MayJoin,
                false => Name::Apart,
            };
        }
        let lead = self.part(index).map_or("", |part| part.lead);
        let name = KnownName::new(lead, letter, number, trail);
        if !known {
            let lone_digit = self
                .run_from(index + 1)
                .is_some_and(|run| matches!(self.spelling(&run), Spelling::LoneDigit { .. }));
            let typed = match lone_digit {
                true => self.words[index + 1].typed(self.text),
                false => written,
            };
            let said = format!("{} {typed}", self.words[index].typed(self.text));
            return Name::Known {
                typed: Written { end, text: said },
                name,
            };
        }
        let written_name = known_names::written(letter, number);
        let listed = self.vocabulary.spelling_of_name(&written_name);
        Name::Known {
            typed: Written {
                end,
                text: format!("{lead}{}{trail}", listed.unwrap_or(&written_name)),
            },
            name,
        }
    }

    fn number_after_capital(&self, index: usize) -> Option<Written> {
        self.following(index)?;
        let start = index + 1;
        if self.says_a_built_in_word(index) || self.says_a_built_in_word(start) {
            return None;
        }
        match self.run_from(start) {
            None => self.written_digits(start),
            Some(run) if self.spoken_measured_to(&run).is_some() => None,
            Some(run) => match self.spelling(&run) {
                Spelling::Written {
                    written,
                    joins: true,
                } => Some(written),
                Spelling::LoneDigit { digit } => Some(Written {
                    end: run.end,
                    text: digit,
                }),
                _ => None,
            },
        }
    }

    fn written_digits(&self, start: usize) -> Option<Written> {
        let digits = self.heard(start).filter(|digits| is_in_digits(digits))?;
        if self.written_measured_to(start).is_some() {
            return None;
        }
        let end = start + 1;
        Some(Written {
            end,
            text: self.punctuated(start, digits, end),
        })
    }

    /// Whether the word at `index` is in a built-in word said there. One a
    /// capital spells on beside says none: "E two E" after "T".
    fn says_a_built_in_word(&self, index: usize) -> bool {
        let earliest = (index + 1).saturating_sub(built_in::longest());
        (earliest..=index).any(|start| {
            built_in::opening(claim::said_from(self.text, self.words, &self.parts, start))
                .is_some_and(|(count, _)| {
                    let over = start..start + count;
                    over.end > index
                        && !built_in_words::spells_on_beside(self.text, self.words, over)
                })
        })
    }

    /// Just past what the digits the recognizer wrote at `index` measure: a
    /// scale they go on with, as in "2 million", or the unit, sign or
    /// meridiem after them.
    fn written_measured_to(&self, index: usize) -> Option<usize> {
        let digits = self.heard(index).filter(|digits| is_in_digits(digits))?;
        let goes_on = self.following(index).is_some_and(ends_on_hundred_or_scale);
        match goes_on {
            true => Some(index + 2),
            false => self.measured_to(index, clock::is_time(digits)),
        }
    }

    fn spoken_measured_to(&self, run: &Range<usize>) -> Option<usize> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        self.measured_to(run.end - 1, grammar::clock(&said).is_some())
    }

    /// Just past what the number ending at `last` measures, where its own
    /// spelling doesn't hold that: a unit's sign, as in "10%", "4 %" or "4
    /// °C", or the unit or meridiem said next.
    fn measured_to(&self, last: usize, is_a_time: bool) -> Option<usize> {
        self.written_unit_to(last).or_else(|| {
            self.is_measured_by_next(last, is_a_time)
                .then_some(last + 2)
        })
    }

    fn written_unit_to(&self, last: usize) -> Option<usize> {
        let trail = self.part(last)?.trail;
        if trail.starts_with(unit::is_sign) {
            return Some(last + 1);
        }
        let sign_next = trail.is_empty()
            && self.part(last + 1).is_some_and(|next| {
                let span = self.words[last].span.end..self.words[last + 1].span.start;
                next.lead.starts_with(unit::is_sign) && !self.text[span].contains('\n')
            });
        let short_unit = || {
            self.following(last).is_some()
                && self.heard(last + 1).is_some_and(unit::is_short_for_a_unit)
        };
        (sign_next || short_unit()).then_some(last + 2)
    }

    /// "times" counts how often, as a unit counts. "am" is also a verb, so
    /// it is a meridiem only when the number `is_a_time`: "7 am", but "P 0
    /// am I".
    fn is_measured_by_next(&self, last: usize, is_a_time: bool) -> bool {
        let Some((next, heard)) = self.following(last).zip(self.heard(last + 1)) else {
            return false;
        };
        let meridiem =
            || Meridiem::parse(heard).is_some_and(|(_, form)| form != Form::AlsoAVerb || is_a_time);
        unit::names_a_unit(next) || next == "times" || meridiem()
    }

    /// The number words from `start` on that read on from each other, with
    /// a "point" or "and" they end on: more speech may still read on from
    /// those. They may not parse as one number, as "one two three" doesn't.
    fn said_from(&self, start: usize) -> Option<Range<usize>> {
        let after_symbol = self.after_symbol(start);
        let first = self.word(start)?;
        if !is_number_word(first) && !(after_symbol && is_oh(first)) {
            return None;
        }
        let mut last = start;
        let mut reads_digits = after_symbol;
        while let Some(next) = self.following(last) {
            if !continues(
                next,
                self.word(last)?,
                self.next_after(last + 1),
                reads_digits,
            ) {
                break;
            }
            reads_digits |= next == "point";
            last += 1;
        }
        Some(start..last + 1)
    }

    fn after_symbol(&self, start: usize) -> bool {
        let Some(last) = start.checked_sub(1) else {
            return false;
        };
        if last == 0 && self.after_typed_symbol {
            return self.part(start).is_some_and(|part| part.lead.is_empty())
                && !self.text[self.words[last].span.end..self.words[start].span.start]
                    .contains('\n');
        }
        self.following(last).is_some() && self.ends_a_symbol_name(last)
    }

    fn ends_a_symbol_name(&self, last: usize) -> bool {
        let earliest = (last + 1).saturating_sub(MAX_NAME_WORDS);
        (earliest..=last).rev().any(|first| {
            let said = (first..=last).map_while(|index| self.word(index));
            leading_name(said).is_some_and(|name| name.word_count == last - first + 1)
        })
    }

    /// The number run that opens at `start`. A "point" or "and" the run
    /// would end on stays outside it.
    fn run_from(&self, start: usize) -> Option<Range<usize>> {
        let mut run = self.said_from(start)?;
        while matches!(self.word(run.end - 1), Some("point" | "and")) {
            run.end -= 1;
        }
        Some(run)
    }

    /// The number `run` says. A year a unit follows has none: "nineteen
    /// ninety nine dollars" may be $19.99.
    fn number(&self, run: &Range<usize>) -> Option<Number> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        let number = Number::parse(&said)?;
        let year_before_a_unit = number.spoken() == Spoken::Halves
            && self
                .following(run.end - 1)
                .is_some_and(|word| Unit::parse(word, &number).is_some());
        (!year_before_a_unit).then_some(number)
    }

    /// The meridiem said right after `run`, and its form.
    fn meridiem_after(&self, run: &Range<usize>) -> Option<(Meridiem, Form)> {
        self.following(run.end - 1)?;
        Meridiem::parse(self.heard(run.end)?)
    }

    /// `run` as a time of day, with the `meridiem` said after it in `form`.
    fn time(&self, run: &Range<usize>, meridiem: Meridiem, form: Form) -> Option<Written> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        let (hour, minutes) = grammar::clock(&said)?;
        if form == Form::AlsoAVerb && minutes.is_none() {
            return None;
        }
        let end = run.end + 1;
        let lead = self.part(run.start).map_or("", |part| part.lead);
        let trail = self.part(run.end).map_or("", |part| part.trail);
        // Before a lowercase word, the period is the abbreviation's alone.
        let next = self
            .words
            .get(end)
            .map(|word| &self.text[word.span.clone()]);
        let trail = if form.drops_period(next) {
            trail.strip_prefix('.').unwrap_or(trail)
        } else {
            trail
        };
        let text = format!("{lead}{}{trail}", meridiem.write(hour, minutes));
        Some(Written { end, text })
    }

    /// The date that opens at `start` on `month`'s name: "March fifth" is
    /// `March 5`, and with its year, `March 5, 2015`.
    fn date(&self, month: Month, start: usize) -> Option<Written> {
        self.following(start)?;
        let (day, day_end) = self.day(start + 1)?;
        let (year, end) = self
            .year_at(day_end)
            .map_or((None, day_end), |(year, end)| (Some(year), end));
        let text = month.write(day, year)?;
        Some(Written {
            end,
            text: self.punctuated(start, &text, end),
        })
    }

    /// The day of a month said as an ordinal from `start`, "fifth",
    /// "twenty-first" or "twenty first", and just past it.
    fn day(&self, start: usize) -> Option<(u128, usize)> {
        let word = self.word(start)?;
        if let Some(day) = ordinal_value(word) {
            return Some((day, start + 1));
        }
        let unit = self.following(start)?;
        Some((compound_ordinal(word, unit)?, start + 2))
    }

    /// The year said by the run that opens at `start`, "twenty fifteen" or
    /// "two thousand one", and where it ends.
    fn year_at(&self, start: usize) -> Option<(u128, usize)> {
        self.following(start - 1)?;
        let run = self.run_from(start)?;
        let year = self
            .number(&run)?
            .integer()
            .filter(|year| (1000..10_000).contains(year))?;
        Some((year, run.end))
    }

    /// Whether the text ends past the month at `index` on nothing but
    /// number words or ordinals: more speech may still say its day.
    fn day_may_follow(&self, index: usize) -> bool {
        self.ends_bare()
            && (index + 1..self.words.len()).all(|at| {
                self.following(at - 1)
                    .is_some_and(|word| is_number_word(word) || is_ordinal(word) || is_oh(word))
            })
    }

    /// `run` as typed digits, when it says three or more digit by digit,
    /// with "o" as a zero after the first: "nine oh five" is `905`.
    fn digit_by_digit(&self, run: &Range<usize>) -> Option<String> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        let (first, rest) = said.split_first()?;
        let spelled = said.len() >= 3
            && is_digit(first)
            && rest.iter().all(|word| is_digit(word) || is_oh(word));
        spelled.then(|| self.digits(run)).flatten()
    }

    /// `run` as a version, with its punctuation.
    fn dotted(&self, run: &Range<usize>) -> Option<String> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        let dotted = grammar::dotted(&said)?;
        Some(self.punctuated(run.start, &dotted, run.end))
    }

    /// `run` read the way the words after "point" are, with its punctuation.
    fn digits(&self, run: &Range<usize>) -> Option<String> {
        let said: Vec<&str> = run.clone().filter_map(|index| self.word(index)).collect();
        let digits = grammar::digits(&said)?;
        Some(self.punctuated(run.start, &digits, run.end))
    }

    fn spelling(&self, run: &Range<usize>) -> Spelling {
        let spoken = self.spoken_spelling(run);
        let Some(next) = self.next_part(run.end - 1) else {
            return spoken;
        };
        if next.lead != "." || !is_in_digits(&next.core) || self.overlaps_phrase(run.start, run.end)
        {
            return spoken;
        }
        let mut text = match spoken {
            Spelling::Written {
                written,
                joins: true,
            } if written.text.ends_with(|c: char| c.is_ascii_digit()) => written.text,
            Spelling::LoneDigit { digit } | Spelling::Joinable { digits: digit } => digit,
            _ => return spoken,
        };
        text.push_str(&self.text[self.words[run.end].span.clone()]);
        Spelling::Written {
            written: Written {
                end: run.end + 1,
                text,
            },
            joins: true,
        }
    }

    /// How `run` types: as a time when a meridiem follows it, else as the
    /// number it says, else as a version, else digit by digit.
    fn spoken_spelling(&self, run: &Range<usize>) -> Spelling {
        if let Some((meridiem, form)) = self.meridiem_after(run) {
            match self.time(run, meridiem, form) {
                Some(written) => {
                    return Spelling::Written {
                        written,
                        joins: false,
                    };
                }
                // "which one am I" says no time, but its number may still type.
                None if form == Form::AlsoAVerb => {}
                None => return Spelling::Words { end: run.end },
            }
        }
        let Some(number) = self.number(run) else {
            if let Some(text) = self.dotted(run).or_else(|| self.digit_by_digit(run)) {
                let written = Written { end: run.end, text };
                return Spelling::Written {
                    written,
                    joins: true,
                };
            }
            return match self.digits(run) {
                Some(digits) => Spelling::Joinable { digits },
                None => Spelling::Words { end: run.end },
            };
        };
        if let Some(counted) = self.counted(&number, run) {
            let text = self.punctuated(run.start, &counted.text, counted.end);
            return Spelling::Written {
                written: Written { text, ..counted },
                joins: false,
            };
        }
        if let Some(end) = self.ordinal_end(run) {
            return Spelling::Words { end };
        }
        let text = self.punctuated(run.start, &number.to_string(), run.end);
        // "one" or "nine" alone reads as a word in prose: "no one knows".
        // Not as the count of a unit: "five gigabytes".
        let counts_a_unit = || {
            self.following(run.end - 1)
                .is_some_and(|word| unit::counts_a_technical_unit(word, &number))
        };
        if run.len() == 1 && number.integer().is_some_and(|digit| digit < 10) && !counts_a_unit() {
            return Spelling::LoneDigit { digit: text };
        }
        Spelling::Written {
            written: Written { end: run.end, text },
            joins: true,
        }
    }

    /// `text` with the punctuation around the words from `start` up to
    /// `end`.
    fn punctuated(&self, start: usize, text: &str, end: usize) -> String {
        let lead = self.part(start).map_or("", |part| part.lead);
        let trail = self.part(end - 1).map_or("", |part| part.trail);
        format!("{lead}{text}{trail}")
    }

    /// Just past the ordinal after `run`, past an "and": "twenty second"
    /// and "one hundred and first" are ordinals, not a number and a word.
    fn ordinal_end(&self, run: &Range<usize>) -> Option<usize> {
        let (word, at) = match self.following(run.end - 1)? {
            "and" => (self.following(run.end)?, run.end + 1),
            word => (word, run.end),
        };
        is_ordinal(word).then_some(at + 1)
    }

    /// `number` with the unit said after `run`.
    fn counted(&self, number: &Number, run: &Range<usize>) -> Option<Written> {
        let unit = Unit::parse(self.following(run.end - 1)?, number)?;
        let unit_at = run.end;
        let with_cents = match unit {
            Unit::Dollar => self.with_cents(number, unit_at),
            Unit::Cent | Unit::Percent => None,
        };
        with_cents.or_else(|| {
            Some(Written {
                end: unit_at + 1,
                text: unit.write(number)?,
            })
        })
    }

    /// `dollars` and the cents said after "dollars" at `dollars_at`, as in
    /// `$5.20`.
    fn with_cents(&self, dollars: &Number, dollars_at: usize) -> Option<Written> {
        let start = self.cents_start(dollars_at);
        self.following(start - 1)?;
        let run = self.run_from(start)?;
        let cents = self.number(&run)?;
        let unit = Unit::parse(self.following(run.end - 1)?, &cents)?;
        let text = unit::dollars_and_cents(dollars, &cents).filter(|_| unit == Unit::Cent)?;
        Some(Written {
            end: run.end + 1,
            text,
        })
    }

    /// Where cents open after "dollars" at `dollars_at`: the next word, or
    /// the one past an "and".
    fn cents_start(&self, dollars_at: usize) -> usize {
        match self.following(dollars_at) {
            Some("and") => dollars_at + 2,
            _ => dollars_at + 1,
        }
    }

    /// Where what the number opening at `start` may still take ends: its
    /// words with a "point" or "and" after them, an "and" an ordinal may
    /// follow, or its dollars with the cents after those.
    fn takes_to(&self, start: usize) -> Option<usize> {
        let said = self.said_from(start)?;
        let Some(dollars_at) = self.dollars_after(&said) else {
            let and = self.following(said.end - 1) == Some("and");
            return Some(said.end + usize::from(and));
        };
        let cents_at = self.cents_start(dollars_at);
        let cents = self
            .following(cents_at - 1)
            .and_then(|_| self.said_from(cents_at));
        Some(cents.map_or(cents_at, |cents| cents.end))
    }

    /// Where "dollars" sits when it counts the number `said` says.
    fn dollars_after(&self, said: &Range<usize>) -> Option<usize> {
        let number = self.number(said)?;
        let unit = Unit::parse(self.following(said.end - 1)?, &number)?;
        (unit == Unit::Dollar).then_some(said.end)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::super::{SentenceBoundary, Sources};
    use super::super::correction::{CorrectionMode, Preceding};
    use super::super::corrector::tests::{listing, streamed};
    use super::super::deferred::DeferredWords;
    use super::super::{VocabularyMatcher, Writing};

    #[rstest]
    #[case(&[("dot", None), ("underscore o dot o", None)], "dot underscore 0.0")]
    #[case(&[("dot underscore", None), ("o dot o", None)], "dot underscore 0.0")]
    #[case(&[("dot twenty", None), ("oh open", None)], "dot twenty oh open")]
    #[case(&[("dot two five", None), ("oh report", None)], "dot 250 report")]
    #[case(&[("forward slash dot", None), ("oh twenty", None)], "/ dot oh twenty")]
    fn a_spoken_zero_keeps_the_symbol_that_lets_it_start_a_number(
        #[case] segments: &[(&str, Option<bool>)],
        #[case] expected: &str,
    ) {
        let vocabulary = VocabularyMatcher::default();
        assert_eq!(streamed(segments, &vocabulary, Writing::Commands), expected);
    }

    fn written(heard: &str) -> String {
        VocabularyMatcher::default()
            .correct_spoken(heard, Writing::Commands)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::decimal("two point five", "2.5")]
    #[case::compound("twenty one apples", "21 apples")]
    #[case::hyphenated_compound("twenty-one apples", "21 apples")]
    #[case::capitalized("Twenty One apples", "21 apples")]
    #[case::hundreds_with_and("one hundred and five", "105")]
    #[case::millions_keep_the_word("two million people", "2 million people")]
    #[case::single_word_of_ten_or_more("top twelve", "top 12")]
    #[case::digit_with_dollars("it costs five dollars", "it costs $5")]
    #[case::one_dollar("one dollar", "$1")]
    #[case::singular_after_a_count("a twenty dollar bill", "a $20 bill")]
    #[case::dollars_with_one_decimal("two point five dollars", "$2.50")]
    #[case::dollars_with_a_scale("two point five billion dollars", "$2.5 billion")]
    #[case::dollars_and_cents("thirteen dollars and forty two cents", "$13.42")]
    #[case::dollars_then_cents("eighteen dollars thirty cents", "$18.30")]
    #[case::dollars_and_one_cent("nine dollars and one cent", "$9.01")]
    #[case::cents("twenty five cents", "$0.25")]
    #[case::digit_with_percent("five percent", "5%")]
    #[case::decimal_percent("two point five percent", "2.5%")]
    #[case::keeps_punctuation_around("(twenty one).", "(21).")]
    #[case::unit_keeps_its_punctuation("five dollars.", "$5.")]
    #[case::trailing_and_stays_a_word("one hundred and then", "100 and then")]
    #[case::trailing_point_stays_a_word("twenty point", "20 point")]
    #[case::each_side_of_or("twenty or thirty", "20 or 30")]
    #[case::and_between_tens_splits("twenty and thirty", "20 and 30")]
    #[case::digit_words_a_symbol_joins("version two dot five", "version 2.5")]
    #[case::written_fraction("(twenty one .05), please", "(21.05), please")]
    #[case::written_fraction_after_joinable_digits("one two .5", "12.5")]
    #[case::decimal_after_a_version_dot("V one dot five point five", "v1.5.5")]
    #[case::digit_word_a_symbol_joins_to_a_number("twenty dot five", "20.5")]
    #[case::digit_words_in_a_chain("one dot two dot three", "1.2.3")]
    #[case::points_in_a_chain("one point two point three", "1.2.3")]
    #[case::version_said_with_points("version two point four point zero", "version 2.4.0")]
    #[case::parts_of_two_digits_said_with_points("two point four point ten", "2.4.10")]
    #[case::letter_before_a_digit("it is a P zero bug", "it is a P0 bug")]
    #[case::letter_before_a_number_of_two_digits("V twelve", "V12")]
    #[case::letter_before_a_decimal("V two point four", "v2.4")]
    #[case::version_past_the_names_said_with_dot("V thirteen dot five", "v13.5")]
    #[case::version_of_zero_said_with_dot("V zero dot five", "v0.5")]
    #[case::letter_before_a_number_no_name_has("use V thirteen now", "use V 13 now")]
    #[case::version_in_brackets("(V two dot five)", "(v2.5)")]
    #[case::name_comes_apart_in_brackets("(P two forward slash four)", "(P 2/4)")]
    #[case::another_letter_before_a_version("B two point four point zero", "B 2.4.0")]
    #[case::known_name_before_a_scale("pay vendor P two million", "pay vendor P 2 million")]
    #[case::known_name_before_spelled_letters("use the V two A P I", "use the V2 API")]
    #[case::known_name_before_a_symbol_and_a_word("use V two hyphen beta", "use V2-beta")]
    #[case::letter_before_numbers_a_symbol_joins(
        "see section P two forward slash four",
        "see section P 2/4"
    )]
    #[case::letter_before_a_decimal_a_symbol_joins_to_a_number(
        "say V eight point five forward slash ten",
        "say V 8.5/10"
    )]
    #[case::letter_before_a_number_said_across_two_spaces("use V one  point two", "use V 1.2")]
    #[case::version_said_with_dot("use V two dot five", "use v2.5")]
    #[case::letter_before_a_decimal_said_with_dot("pay P two dot five", "pay P 2.5")]
    #[case::version_said_with_dot_before_a_number_a_symbol_joins(
        "say V eight dot five forward slash ten",
        "say V 8.5/10"
    )]
    #[case::known_name_before_a_symbol_and_a_built_in_word(
        "save V two forward slash four K dot mov",
        "save V2/4K.mov"
    )]
    #[case::known_name_before_a_symbol_name_a_comma_parts(
        "roll V two back, slash four items",
        "roll V2 back, slash four items"
    )]
    #[case::known_name_before_symbols_that_open_a_path(
        "run V two dot forward slash 2 dot sh",
        "run V2 ./2.sh"
    )]
    #[case::letter_no_name_takes_before_a_number("P ninety nine", "P 99")]
    #[case::letter_before_digits_the_model_wrote("P 0 bug", "P0 bug")]
    #[case::letter_before_a_version("V two point four point zero", "v2.4.0")]
    #[case::letter_keeps_punctuation_around("(P zero).", "(P0).")]
    #[case::letter_before_a_unit("P four percent", "P 4%")]
    #[case::letter_before_a_number_word_and_a_unit_sign(
        "set position V ten% higher",
        "set position V 10% higher"
    )]
    #[case::letter_before_a_technical_unit("P four gigabytes", "P 4 gigabytes")]
    #[case::letter_before_a_digit_and_the_verb_am("what P zero am I fixing", "what P0 am I fixing")]
    #[case::letter_before_a_version_with_an_oh("V one point oh point two", "v1.0.2")]
    #[case::decimal_a_symbol_joins_before_a_unit("five dot six gigabytes", "5.6 gigabytes")]
    #[case::letter_before_a_decimal_the_model_wrote("V 2.5", "v2.5")]
    #[case::letter_after_a_mark_and_a_letter("T. P zero", "T. P0")]
    #[case::small_v_said_as_a_capital("use V one", "use V1")]
    #[case::letter_in_prose("vitamin B twelve", "vitamin B 12")]
    #[case::acronym_before_a_digit("H T T P two", "HTTP two")]
    #[case::digit_before_a_technical_unit("add five gigabytes", "add 5 gigabytes")]
    #[case::one_before_a_technical_unit("one gigabyte", "1 gigabyte")]
    #[case::o_outside_a_decimal("ten oh my", "10 oh my")]
    #[case::o_before_punctuation("ten oh, my", "10 oh, my")]
    #[case::digit_word_a_symbol_joins_to_a_word("user underscore one", "user_one")]
    #[case::digits_inside_a_longer_join("user underscore one dot two", "user_1.2")]
    #[case::word_after_joined_digits("two dot five underscore user", "2.5_user")]
    #[case::digits_after_a_symbol("thirty dot one zero zero", "30.100")]
    #[case::digit_words_after_a_symbol("three dot one four", "3.14")]
    #[case::zeros_around_a_symbol("zero dot zero one", "0.01")]
    #[case::digits_on_both_sides("one nine two dot one six eight", "192.168")]
    #[case::digits_after_a_version("version two dot one zero", "version 2.10")]
    #[case::oh_opening_digits_after_a_symbol("thirty dot o one", "30.01")]
    #[case::oh_after_a_name_of_two_words("thirty back slash o one", "30\\01")]
    #[case::oh_inside_digits_after_a_symbol("three dot one oh one", "3.101")]
    #[case::digits_the_model_wrote_before_a_symbol("30 dot one zero zero", "30.100")]
    #[case::digit_word_beside_a_scale_word("two million dot five", "2 million dot five")]
    #[case::digit_word_beside_dollars("two dot five dollars", "two dot $5")]
    #[case::digit_word_beside_a_scale_alone("hundred underscore five", "hundred_five")]
    #[case::number_before_a_measure("twenty kilograms", "20 kilograms")]
    #[case::number_after_a_hyphen("utf hyphen sixteen", "utf-16")]
    #[case::number_after_a_hyphen_opening_the_dictation("hyphen nineteen", "-19")]
    #[case::dollars_before_other_words("five dollars and twenty people", "$5 and 20 people")]
    // "x minus ten" may be a sum, so "minus" never signs a number.
    #[case::minus_stays_a_word("x minus ten", "x minus 10")]
    #[case::year("in twenty fifteen", "in 2015")]
    #[case::year_with_oh("twenty oh five", "2005")]
    #[case::digit_words("room nine five five", "room 955")]
    #[case::digit_words_with_oh("python one oh one", "python 101")]
    #[case::digit_words_opening_on_zero("zero two one three nine", "02139")]
    #[case::digit_words_a_symbol_joins("user underscore one two three", "user_123")]
    #[case::time("at nine fifty five pm", "at 9:55 PM")]
    #[case::time_with_oh("nine oh five am", "9:05 AM")]
    #[case::time_past_noon("twelve thirty PM", "12:30 PM")]
    #[case::hour("three pm", "3 PM")]
    #[case::hour_with_periods("three p.m.", "3 PM.")]
    #[case::hour_in_capitals("Three AM", "3 AM")]
    #[case::time_before_am("nine fifty five am", "9:55 AM")]
    #[case::periods_before_a_lowercase_word("at three p.m. we left", "at 3 PM we left")]
    #[case::periods_before_a_comma("three p.m., then", "3 PM, then")]
    #[case::periods_ending_a_sentence("three p.m. We left", "3 PM. We left")]
    #[case::date("on March fifth", "on March 5")]
    #[case::date_in_lowercase("june twenty first", "June 21")]
    #[case::date_in_may("May first", "May 1")]
    #[case::date_with_a_hyphenated_ordinal("March twenty-first", "March 21")]
    #[case::date_with_a_year("March fifth twenty fifteen", "March 5, 2015")]
    #[case::date_with_a_counted_year("June fifth two thousand one", "June 5, 2001")]
    #[case::date_with_its_comma("March fifth, twenty fifteen", "March 5, 2015")]
    #[case::date_with_punctuation_after("(March fifth).", "(March 5).")]
    #[case::month_and_year("March twenty fifteen", "March 2015")]
    #[case::last_day_of_a_month("April thirtieth", "April 30")]
    #[case::thousands_of_dollars("two thousand four hundred and fifty dollars", "$2,450")]
    #[case::millions_of_dollars_in_digits("one million two hundred thousand dollars", "$1,200,000")]
    #[case::thousands_of_dollars_with_a_decimal(
        "one thousand two hundred point zero five dollars",
        "$1,200.05"
    )]
    #[case::thousands_of_dollars_with_one_decimal(
        "one thousand two hundred point five dollars",
        "$1,200.50"
    )]
    #[case::thousands_of_dollars_and_cents(
        "one thousand two hundred dollars and five cents",
        "$1,200.05"
    )]
    #[case::thousands_of_dollars_in_cents("one hundred twenty thousand five cents", "$1,200.05")]
    #[case::thousands_with_no_unit("two thousand four hundred and fifty people", "2450 people")]
    #[case::thousands_of_percent("two thousand percent", "2000%")]
    fn writes(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(written(heard), typed);
    }

    #[rstest]
    #[case::pronoun("no one knows")]
    #[case::zero_alone("zero")]
    #[case::ordinal_word("give me a second")]
    #[case::first("first of all")]
    #[case::range_of_digit_words("it is a nine to five job")]
    #[case::compound_ordinal("the twenty second of May")]
    #[case::ordinal_past_an_and("one hundred and first")]
    #[case::hyphenated_ordinal("the one hundred twenty-second time")]
    #[case::digit_words_in_curly_quotes("\u{201c}two dot five\u{201d}")]
    #[case::measure("two kilograms")]
    #[case::another_currency("five euros")]
    #[case::scale_word_first("a hundred people")]
    #[case::scale_word_first_before_more("a hundred and fifty")]
    #[case::run_with_no_one_form("fifty fifty")]
    #[case::and_between_digit_words("one and two")]
    #[case::year_before_dollars("nineteen ninety nine dollars")]
    #[case::time_with_a_lead_under_thirteen("twelve thirty")]
    #[case::time_with_oh("ten oh five")]
    #[case::digit_word_then_tens("room nine fifty five")]
    #[case::two_digit_words("a one two punch")]
    #[case::digit_words_opening_on_oh("oh one two")]
    #[case::year_lead_before_oh_and_a_teen("twenty oh fifteen")]
    #[case::hour_out_of_range("thirteen thirty pm")]
    #[case::am_after_a_lone_digit("which one am I")]
    #[case::may_as_a_verb("you may first need to sign in")]
    #[case::cardinal_day_in_prose("in June five of us went")]
    #[case::day_past_the_month("February thirtieth")]
    #[case::month_alone("the end of March")]
    #[case::digit_run_beside_a_word("user underscore one two")]
    #[case::point_without_a_number_before("point five")]
    #[case::points_before_a_scale("one point two point three million")]
    #[case::small_letter_before_a_digit("v one")]
    #[case::letter_of_no_known_name("B one")]
    #[case::number_past_a_known_name("the P five case")]
    #[case::letter_spelled_after_the_number("H two O is water")]
    #[case::mark_between_a_letter_and_a_digit("P. zero")]
    #[case::letters_spelled_before_a_digit("T P zero")]
    #[case::letter_before_a_percent_the_model_wrote("the P 4% case")]
    #[case::letter_before_digits_and_a_unit("the P 4 percent case")]
    #[case::letter_before_digits_and_a_time("meet at gate P 4 PM")]
    #[case::letter_before_digits_and_a_unit_sign("rotate part P 3° clockwise")]
    #[case::letter_before_digits_and_a_cent_sign("pay vendor P 2¢ per unit")]
    #[case::letter_before_digits_and_a_unit_in_short("give VM P 4 GB of RAM")]
    #[case::letter_before_digits_and_a_lowercase_meridiem("meet at gate P 4 am tomorrow")]
    #[case::letter_before_a_digit_word_and_a_lowercase_meridiem("meet at gate P four am tomorrow")]
    #[case::letter_before_digits_a_number_word_goes_on("pay contractor P 2 million dollars")]
    #[case::letter_before_a_rating("I rate plan V 8.5/10")]
    #[case::letter_before_a_temperature("keep chamber P 4 °C warmer")]
    #[case::letter_before_a_unit_written_with_the_micro_sign("wait on node P 4 µs")]
    #[case::letter_before_a_rate("wait on node P 4 MB/s")]
    #[case::letter_before_a_count_of_times("press P four times")]
    #[case::letter_before_a_number_with_a_zero_first("use Q 04 today")]
    #[case::letter_two_spaces_before_a_number("use V  one")]
    #[case::digit_before_seconds("give me two seconds")]
    #[case::one_bit_in_prose("I don't care one bit")]
    #[case::plural_unit_after_one("one gigabytes")]
    #[case::plural_after_one("one dollars")]
    #[case::comma_between("one, two")]
    #[case::comma_before_fraction("two, .5")]
    #[case::fraction_on_another_line("two\n.5")]
    #[case::numbered_suffix("two .5a files")]
    #[case::line_break_between("one\ntwo")]
    #[case::digits_the_model_wrote("2 point 5")]
    #[case::dollars_the_model_wrote_in_digits("2450 dollars")]
    #[case::empty("")]
    fn leaves_unchanged(#[case] heard: &str) {
        assert_eq!(written(heard), heard);
    }

    #[rstest]
    #[case::automatic("auto")]
    #[case::german("de")]
    fn written_versions_keep_the_listed_case(#[case] language: &str) {
        let corrected = listing(&["V1.2"]).correct_spoken_in(
            "install V 1.2",
            Writing::Commands,
            &language.parse().unwrap(),
        );
        assert_eq!(
            corrected.map(|text| text.text).as_deref(),
            Some("install V1.2")
        );
    }

    #[rstest]
    #[case::said_with_point("V1.2", "install V one point two", "install V1.2")]
    #[case::written_fraction("V1.2", "install V one .2", "install V1.2")]
    #[case::said_with_dot("V1.2.3", "install V one dot two dot three", "install V1.2.3")]
    fn a_known_name_types_the_spelling_the_dictionary_lists(
        #[case] listed: &str,
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        let corrected = listing(&[listed]).correct_spoken(heard, Writing::Commands);
        assert_eq!(
            corrected.map(|corrected| corrected.text).as_deref(),
            Some(typed)
        );
    }

    #[rstest]
    #[case::of_no_known_name("go with plan C")]
    #[case::before_digits_past_the_known_names("go to room Q 23")]
    fn a_capital_no_more_speech_gives_a_name_types_at_once(#[case] text: &str) {
        let undeferred = DeferredWords::default().defer(
            text,
            Sources::default(),
            SentenceBoundary::Unknown,
            &CorrectionMode::ENGLISH_COMMANDS,
            &VocabularyMatcher::default(),
            |_| Preceding::Start,
        );
        assert_eq!(undeferred.text, text);
    }
}
