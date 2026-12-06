//! The names a capital and the number after it make: `P0`, `v2.4`.

use std::ops::RangeInclusive;

// A short list on purpose: any other letter before a number is plain talk
// as often as a name. In order: a priority, a quarter, a version or an
// engine, a heading, a chip, and `S3`.
const KNOWN_NAMES: [(&str, RangeInclusive<u8>); 6] = [
    ("P", 0..=4),
    ("Q", 1..=4),
    ("V", 1..=12),
    ("H", 1..=6),
    ("M", 1..=4),
    ("S", 3..=3),
];

pub(super) fn opens_a_known_name(letter: &str) -> bool {
    KNOWN_NAMES.iter().any(|(capital, _)| *capital == letter)
}

/// A version after "V" is a known name too: `v2.4`. Only the plain
/// spelling of `number` names: "Q 04" and "P 2 million" are no `Q4` or
/// `P2`.
pub(super) fn is_known_name(letter: &str, number: &str) -> bool {
    if letter == "V" && is_version(number) {
        return true;
    }
    let plain = number.parse::<u8>().ok();
    plain
        .filter(|plain| plain.to_string() == number)
        .is_some_and(|number| {
            KNOWN_NAMES
                .iter()
                .any(|(capital, numbers)| *capital == letter && numbers.contains(&number))
        })
}

/// Whether a version may open on `number` after "V", as `v13.5` does.
pub(super) fn may_open_a_version(letter: &str, number: &str) -> bool {
    letter == "V"
        && number
            .parse::<u64>()
            .is_ok_and(|plain| plain.to_string() == number)
}

/// A capital and the number after it, with the marks around them: `(V`
/// and `13)`. A spoken symbol may still join numbers on to the number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KnownName {
    lead: String,
    letter: String,
    number: String,
    trail: String,
}

impl KnownName {
    pub(super) fn new(lead: &str, letter: &str, number: &str, trail: &str) -> Self {
        Self {
            lead: lead.to_owned(),
            letter: letter.to_owned(),
            number: number.to_owned(),
            trail: trail.to_owned(),
        }
    }

    pub(super) fn number(&self) -> &str {
        &self.number
    }

    /// Whether the capital and number make a known name with nothing joined
    /// on: `P2`, but not "V 13".
    pub(super) fn names_alone(&self) -> bool {
        is_known_name(&self.letter, &self.number)
    }

    /// The name with a space before its number: `P 2`.
    pub(super) fn typed_apart(&self) -> String {
        let Self {
            lead,
            letter,
            number,
            trail,
        } = self;
        format!("{lead}{letter} {number}{trail}")
    }

    /// What the name types before `more` joined on to its number, when the
    /// two still make a known name: `v2` before `.5`. A mark after the
    /// number ends it.
    pub(super) fn typed_before(&self, more: &str) -> Option<String> {
        let whole = format!("{}{more}", self.number);
        (self.trail.is_empty() && is_known_name(&self.letter, &whole)).then(|| {
            format!(
                "{}{}{}",
                self.lead,
                letter_of(&self.letter, &whole),
                self.number
            )
        })
    }
}

pub(super) fn written(letter: &str, number: &str) -> String {
    format!("{}{number}", letter_of(letter, number))
}

/// A version takes a lowercase `v`, as release tags do: `v2.4`, but `V8`.
fn letter_of<'l>(letter: &'l str, number: &str) -> &'l str {
    match letter == "V" && is_version(number) {
        true => "v",
        false => letter,
    }
}

/// Digits that dots part, and nothing else: a rating, as `8.5/10`, is none.
fn is_version(number: &str) -> bool {
    let is_digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    number.contains('.') && number.split('.').all(is_digits)
}
