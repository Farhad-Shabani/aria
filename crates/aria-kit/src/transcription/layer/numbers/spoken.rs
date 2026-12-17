use super::super::claim::Parts;
use super::super::number_words::{
    Next, NumberWord, compound_ordinal, continues, ends_on_hundred_or_scale, is_digit,
    is_number_word, is_oh, is_ordinal, ordinal_value,
};
use super::clock::{self, Form, Meridiem};
use super::grammar::{self, Number};
use super::is_in_digits;
use super::unit::Unit;

/// Bounds lookahead when matching written numbers and holdback when keeping
/// number phrases whole.
const MAX_NUMBER_PHRASE_WORDS: usize = 12;

const OPEN_MARKS: [char; 7] = ['"', '\'', '(', '[', '{', '\u{201c}', '\u{2018}'];
const CLOSE_MARKS: [char; 13] = [
    '.', ',', ';', ':', '!', '?', '"', '\'', ')', ']', '}', '\u{201d}', '\u{2019}',
];

/// Pre-tokenized spoken words for matching [`WrittenNumber`] values against a
/// word slice without re-parsing per cell.
pub(in crate::transcription) struct SpokenWords<'a> {
    entries: Vec<SpokenEntry<'a>>,
}

struct SpokenEntry<'a> {
    heard: &'a str,
    core: String,
    written: Option<WrittenNumber>,
    breaks_before: bool,
    has_sign_lead: bool,
    breaks_after: bool,
    opens_spoken: bool,
    in_number_phrase: bool,
}

impl<'a> SpokenWords<'a> {
    pub(in crate::transcription) fn from_words(words: impl IntoIterator<Item = &'a str>) -> Self {
        Self::from_words_with_written(words, None)
    }

    pub(in crate::transcription) fn from_words_with_written(
        words: impl IntoIterator<Item = &'a str>,
        preparsed: Option<&[Option<WrittenNumber>]>,
    ) -> Self {
        let entries = words
            .into_iter()
            .enumerate()
            .map(|(index, raw)| {
                let parts = Parts::of(raw);
                let heard = heard_slice(raw, &parts);
                let written = match preparsed {
                    Some(parsed) => parsed.get(index).cloned().flatten(),
                    None => WrittenNumber::parse(raw),
                };
                let opens_spoken = written.is_some()
                    || is_number_word(&parts.core)
                    || is_ordinal(&parts.core)
                    || is_oh(&parts.core)
                    || is_in_digits(&parts.core);
                let in_number_phrase = opens_spoken || is_phrase_continuation(&parts.core, heard);
                SpokenEntry {
                    heard,
                    core: parts.core,
                    written,
                    breaks_before: !parts.lead.is_empty(),
                    has_sign_lead: !parts.lead.chars().all(|c| OPEN_MARKS.contains(&c)),
                    breaks_after: !parts.trail.is_empty(),
                    opens_spoken,
                    in_number_phrase,
                }
            })
            .collect();
        Self { entries }
    }
}

/// A single written number token parsed for spoken-equivalence matching.
#[derive(Debug, Clone)]
pub(in crate::transcription) struct WrittenNumber {
    kind: Kind,
}

impl PartialEq for WrittenNumber {
    fn eq(&self, other: &Self) -> bool {
        if self.kind == other.kind {
            return true;
        }
        match (&self.kind, &other.kind) {
            (
                Kind::Dollars {
                    whole: a,
                    cents: ca,
                },
                Kind::Dollars {
                    whole: b,
                    cents: cb,
                },
            ) => a == b && ca.unwrap_or(0) == cb.unwrap_or(0),
            (Kind::Plain(Plain::Digits(a)), Kind::Plain(Plain::Integer { digits: b, .. }))
            | (Kind::Plain(Plain::Integer { digits: a, .. }), Kind::Plain(Plain::Digits(b))) => {
                a == b
            }
            (Kind::Clock { hour, minutes }, Kind::Plain(Plain::Decimal { whole, fraction }))
            | (Kind::Plain(Plain::Decimal { whole, fraction }), Kind::Clock { hour, minutes }) => {
                hour == whole
                    && fraction.len() == 2
                    && fraction.parse::<u128>().ok() == Some(*minutes)
            }
            _ => false,
        }
    }
}

impl Eq for WrittenNumber {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Dollars {
        whole: u128,
        cents: Option<u8>,
    },
    Percent(Plain),
    Ordinal(u128),
    MeridiemTime {
        hour: u128,
        minutes: Option<u128>,
        meridiem: Meridiem,
    },
    Clock {
        hour: u128,
        minutes: u128,
    },
    Plain(Plain),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Plain {
    /// Whole count without leading zeros, as `2025` or `2,400`.
    Integer { value: u128, digits: String },
    /// Digit sequence read digit by digit, as `555-1234` or `02139`.
    Digits(String),
    /// Decimal or dot-separated clock time, as `1.2` or `7.45`.
    Decimal { whole: u128, fraction: String },
    /// Version with two or more dots, as `2.4.0`.
    Dotted(String),
}

impl WrittenNumber {
    pub(in crate::transcription) fn parse(word: &str) -> Option<Self> {
        let raw = trim_outer_marks(word);
        if raw.is_empty() || !has_written_number_byte(raw) {
            return None;
        }
        if !raw.bytes().any(|b| b.is_ascii_digit()) {
            return parse_hyphenated_word(raw).map(|kind| Self { kind });
        }
        let kind = parse_dollars(raw)
            .or_else(|| parse_percent(raw))
            .or_else(|| parse_meridiem_time(raw))
            .or_else(|| parse_ordinal(raw))
            .or_else(|| parse_clock(raw))
            .or_else(|| parse_plain(raw).map(Kind::Plain))?;
        Some(Self { kind })
    }

    /// Parses each word into a [`WrittenNumber`], returning `None` without
    /// allocating when no word contains a written number.
    pub(in crate::transcription) fn parse_all<'a>(
        words: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<Option<Self>>> {
        let mut iter = words.into_iter();
        let mut parsed: Option<Vec<Option<Self>>> = None;
        let mut seen = 0;
        for word in &mut iter {
            let number = Self::parse(word);
            if let Some(list) = &mut parsed {
                list.push(number);
            } else if number.is_some() {
                let mut list = vec![None; seen];
                list.push(number);
                parsed = Some(list);
            } else {
                seen += 1;
            }
        }
        parsed
    }

    /// Whether `words` at `at` alone says this written number.
    pub(in crate::transcription) fn said_by(&self, words: &SpokenWords<'_>, at: usize) -> bool {
        let Some(entry) = words.entries.get(at) else {
            return false;
        };
        if entry.core.is_empty() || !entry.opens_spoken {
            return false;
        }
        if let Some(other) = &entry.written {
            return self == other;
        }
        if entry.has_sign_lead {
            return false;
        }
        let core = [entry.core.as_str()];
        self.matches_entries(std::slice::from_ref(entry), &core)
    }

    /// How many leading words of `words` from `from` say this written number,
    /// taking the longest match within [`MAX_NUMBER_PHRASE_WORDS`] without
    /// crossing outer punctuation.
    pub(in crate::transcription) fn said_in(
        &self,
        words: &SpokenWords<'_>,
        from: usize,
    ) -> Option<usize> {
        let first = words.entries.get(from)?;
        if first.core.is_empty() || !first.opens_spoken {
            return None;
        }
        if let Some(other) = &first.written {
            if self == other {
                return Some(1);
            }
            let opens_compound = matches!(other.kind, Kind::Plain(_) | Kind::Clock { .. })
                || (matches!(other.kind, Kind::Dollars { cents: None, .. })
                    && matches!(self.kind, Kind::Dollars { .. }));
            if !opens_compound {
                return None;
            }
        } else if first.has_sign_lead {
            return None;
        }
        let limit = (words.entries.len() - from).min(MAX_NUMBER_PHRASE_WORDS);
        let mut run_len = 0;
        for offset in 0..limit {
            let entry = &words.entries[from + offset];
            if entry.core.is_empty()
                || !entry.in_number_phrase
                || (offset > 0 && entry.breaks_before)
            {
                break;
            }
            run_len = offset + 1;
            if entry.breaks_after {
                break;
            }
        }
        if run_len == 0 {
            return None;
        }
        let slice = &words.entries[from..from + run_len];
        let mut cores = [""; MAX_NUMBER_PHRASE_WORDS];
        for (slot, entry) in cores.iter_mut().zip(slice) {
            *slot = entry.core.as_str();
        }
        let mut longest = None;
        for len in 1..=run_len {
            if self.matches_entries(&slice[..len], &cores[..len]) {
                longest = Some(len);
            }
        }
        longest
    }

    fn matches_entries(&self, words: &[SpokenEntry<'_>], cores: &[&str]) -> bool {
        match &self.kind {
            Kind::Dollars { whole, cents } => matches_dollars(*whole, *cents, words, cores),
            Kind::Percent(plain) => matches_percent(plain, cores),
            Kind::Ordinal(value) => matches_ordinal(*value, cores),
            Kind::MeridiemTime {
                hour,
                minutes,
                meridiem,
            } => matches_meridiem_time(*hour, *minutes, *meridiem, words, cores),
            Kind::Clock { hour, minutes } => grammar::clock(cores) == Some((*hour, Some(*minutes))),
            Kind::Plain(plain) => matches_plain(plain, cores),
        }
    }
}

fn has_written_number_byte(raw: &str) -> bool {
    raw.bytes().any(|b| b.is_ascii_digit() || b == b'-')
}

fn heard_slice<'a>(raw: &'a str, parts: &Parts<'_>) -> &'a str {
    &raw[parts.lead.len()..raw.len() - parts.trail.len()]
}

fn trim_outer_marks(word: &str) -> &str {
    word.trim_start_matches(OPEN_MARKS)
        .trim_end_matches(CLOSE_MARKS)
}

fn parse_hyphenated_word(raw: &str) -> Option<Kind> {
    let lower = raw.to_lowercase();
    if is_number_word(&lower) {
        let value = Number::parse(&[lower.as_str()])?.whole_value()?;
        return Some(Kind::Plain(Plain::Integer {
            value,
            digits: value.to_string(),
        }));
    }
    ordinal_value(&lower).map(Kind::Ordinal)
}

fn parse_cents_fraction(frac: &str) -> Option<u8> {
    if !is_ascii_digits(frac) {
        return None;
    }
    match frac.len() {
        1 => frac.parse::<u8>().ok()?.checked_mul(10),
        2 => frac.parse::<u8>().ok(),
        _ => None,
    }
}

fn parse_dollars(raw: &str) -> Option<Kind> {
    let body = raw.strip_prefix('$')?;
    if let Some((whole_str, frac_str)) = body.split_once('.') {
        let whole_digits = strip_thousands(whole_str)?;
        if whole_digits.is_empty() {
            return None;
        }
        let whole = whole_digits.parse::<u128>().ok()?;
        let cents = parse_cents_fraction(frac_str)?;
        return Some(Kind::Dollars {
            whole,
            cents: Some(cents),
        });
    }
    let whole_digits = strip_thousands(body)?;
    let whole = whole_digits.parse::<u128>().ok()?;
    Some(Kind::Dollars { whole, cents: None })
}

fn parse_percent(raw: &str) -> Option<Kind> {
    let body = raw.strip_suffix('%')?;
    let plain = parse_plain(body)?;
    matches!(plain, Plain::Integer { .. } | Plain::Decimal { .. }).then_some(Kind::Percent(plain))
}

fn parse_clock_or_hour(body: &str) -> Option<(u128, Option<u128>)> {
    if let Some((hour, minutes)) =
        parse_clock_parts(body, ':').or_else(|| parse_clock_parts(body, '.'))
    {
        return Some((hour, Some(minutes)));
    }
    if !is_ascii_digits(body) {
        return None;
    }
    let hour = body.parse::<u128>().ok()?;
    (1..=12).contains(&hour).then_some((hour, None))
}

fn parse_meridiem_time(raw: &str) -> Option<Kind> {
    let lower = raw.to_ascii_lowercase();
    let (body, meridiem) = if let Some(body) = lower.strip_suffix("am") {
        (body, Meridiem::Am)
    } else {
        (lower.strip_suffix("pm")?, Meridiem::Pm)
    };
    let (hour, minutes) = parse_clock_or_hour(body)?;
    Some(Kind::MeridiemTime {
        hour,
        minutes,
        meridiem,
    })
}

fn parse_ordinal(raw: &str) -> Option<Kind> {
    let lower = raw.to_ascii_lowercase();
    let (body, suffix) = ["st", "nd", "rd", "th"]
        .into_iter()
        .find_map(|suffix| lower.strip_suffix(suffix).map(|body| (body, suffix)))?;
    let digits = strip_thousands(body)?;
    let value = digits.parse::<u128>().ok()?;
    if value == 0 {
        return None;
    }
    let expected = match value % 100 {
        11..=13 => "th",
        _ => match value % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    (suffix == expected).then_some(Kind::Ordinal(value))
}

fn parse_clock(raw: &str) -> Option<Kind> {
    let (hour, minutes) = parse_clock_parts(raw, ':')?;
    Some(Kind::Clock { hour, minutes })
}

fn parse_clock_parts(raw: &str, sep: char) -> Option<(u128, u128)> {
    let (hour_str, min_str) = raw.split_once(sep)?;
    if !is_ascii_digits(hour_str) || min_str.len() != 2 || !is_ascii_digits(min_str) {
        return None;
    }
    let hour = hour_str.parse::<u128>().ok()?;
    let minutes = min_str.parse::<u128>().ok()?;
    ((1..=12).contains(&hour) && minutes < 60).then_some((hour, minutes))
}

fn parse_plain(raw: &str) -> Option<Plain> {
    if raw.contains('-') {
        let mut digits = String::new();
        for part in raw.split('-') {
            if !is_ascii_digits(part) {
                return None;
            }
            digits.push_str(part);
        }
        return (digits.len() >= 3).then_some(Plain::Digits(digits));
    }
    if raw.contains('.') {
        let parts: Vec<&str> = raw.split('.').collect();
        if parts.len() == 2 {
            let whole_digits = strip_thousands(parts[0])?;
            let frac = parts[1];
            if !is_ascii_digits(frac) {
                return None;
            }
            let whole = whole_digits.parse::<u128>().ok()?;
            return Some(Plain::Decimal {
                whole,
                fraction: frac.to_owned(),
            });
        }
        if parts.len() >= 3 && parts.iter().all(|part| is_ascii_digits(part)) {
            return Some(Plain::Dotted(raw.to_owned()));
        }
        return None;
    }
    let digits = strip_thousands(raw)?;
    if digits.len() > 1 && digits.starts_with('0') {
        return (digits.len() >= 3).then_some(Plain::Digits(digits));
    }
    let value = digits.parse::<u128>().ok()?;
    Some(Plain::Integer { value, digits })
}

fn strip_thousands(raw: &str) -> Option<String> {
    if !raw.contains(',') {
        return is_ascii_digits(raw).then(|| raw.to_owned());
    }
    let mut parts = raw.split(',');
    let first = parts.next()?;
    if first.is_empty() || first.len() > 3 || !is_ascii_digits(first) {
        return None;
    }
    let mut digits = String::from(first);
    for group in parts {
        if group.len() != 3 || !is_ascii_digits(group) {
            return None;
        }
        digits.push_str(group);
    }
    Some(digits)
}

fn is_ascii_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn matches_plain(plain: &Plain, cores: &[&str]) -> bool {
    match plain {
        Plain::Integer { value, digits } => {
            if Number::parse(cores).and_then(|number| number.whole_value()) == Some(*value) {
                return true;
            }
            digits.len() >= 3 && grammar::digits(cores).as_deref() == Some(digits.as_str())
        }
        Plain::Digits(digits) => {
            digits.len() >= 3 && grammar::digits(cores).as_deref() == Some(digits.as_str())
        }
        Plain::Decimal { whole, fraction } => {
            if let Some(number) = Number::parse(cores)
                && number.decimal_parts() == Some((*whole, fraction.as_str()))
            {
                return true;
            }
            if (1..=12).contains(whole)
                && fraction.len() == 2
                && let Ok(minutes) = fraction.parse::<u128>()
                && minutes < 60
                && grammar::clock(cores) == Some((*whole, Some(minutes)))
            {
                return true;
            }
            false
        }
        Plain::Dotted(expected) => grammar::dotted(cores).as_deref() == Some(expected.as_str()),
    }
}

fn matches_dollars(
    whole: u128,
    cents: Option<u8>,
    words: &[SpokenEntry<'_>],
    cores: &[&str],
) -> bool {
    let Some((&last, before)) = cores.split_last() else {
        return false;
    };
    if before.is_empty() {
        return false;
    }
    match Unit::named(last) {
        Some(Unit::Dollar) => match parse_amount(before) {
            Some(Amount::Whole(integer)) => integer == whole && matches!(cents, None | Some(0)),
            Some(Amount::Decimal(num_whole, frac)) => {
                parse_cents_fraction(&frac).is_some_and(|parsed_cents| {
                    num_whole == whole && parsed_cents == cents.unwrap_or(0)
                })
            }
            None => false,
        },
        Some(Unit::Cent) => {
            if let Some(WrittenNumber {
                kind:
                    Kind::Dollars {
                        whole: lead_whole,
                        cents: None,
                    },
            }) = &words[0].written
            {
                let rest = &before[1..];
                let cent_words = rest.strip_prefix(&["and"]).unwrap_or(rest);
                if cent_words.is_empty() {
                    return false;
                }
                let parsed_cents = parse_amount(cent_words)
                    .and_then(Amount::whole)
                    .filter(|&value| value < 100)
                    .and_then(|value| u8::try_from(value).ok());
                return *lead_whole == whole
                    && parsed_cents.is_some_and(|c| c == cents.unwrap_or(0));
            }
            if let Some(dollar_at) = before
                .iter()
                .position(|word| Unit::named(word) == Some(Unit::Dollar))
            {
                let dollar_words = &before[..dollar_at];
                let rest = &before[dollar_at + 1..];
                let cent_words = rest.strip_prefix(&["and"]).unwrap_or(rest);
                if dollar_words.is_empty() || cent_words.is_empty() {
                    return false;
                }
                let (Some(dollars), Some(cent_num)) =
                    (parse_amount(dollar_words), parse_amount(cent_words))
                else {
                    return false;
                };
                let parsed_cents = cent_num
                    .whole()
                    .filter(|&value| value < 100)
                    .and_then(|value| u8::try_from(value).ok());
                return dollars.whole() == Some(whole)
                    && parsed_cents.is_some_and(|c| c == cents.unwrap_or(0));
            }
            if whole == 0
                && let Some(cent_num) = parse_amount(before).and_then(Amount::whole)
            {
                return cents.is_some_and(|c| u128::from(c) == cent_num);
            }
            false
        }
        _ => false,
    }
}

fn matches_percent(plain: &Plain, cores: &[&str]) -> bool {
    let Some((&last, before)) = cores.split_last() else {
        return false;
    };
    if Unit::named(last) != Some(Unit::Percent) || before.is_empty() {
        return false;
    }
    if before.len() == 1 && parse_plain(before[0]).as_ref() == Some(plain) {
        return true;
    }
    matches_plain(plain, before)
}

fn matches_ordinal(value: u128, cores: &[&str]) -> bool {
    match cores {
        [single] => ordinal_value(single) == Some(value),
        [tens, unit] => compound_ordinal(tens, unit) == Some(value),
        _ => false,
    }
}

fn matches_meridiem_time(
    hour: u128,
    minutes: Option<u128>,
    meridiem: Meridiem,
    words: &[SpokenEntry<'_>],
    cores: &[&str],
) -> bool {
    let Some((last, _)) = words.split_last() else {
        return false;
    };
    let Some((_, before_cores)) = cores.split_last() else {
        return false;
    };
    if before_cores.is_empty() {
        return false;
    }
    let Some((parsed_meridiem, _)) = Meridiem::parse(last.heard) else {
        return false;
    };
    if parsed_meridiem != meridiem {
        return false;
    }
    if before_cores.len() == 1
        && let Some(parsed) = parse_clock_or_hour(before_cores[0])
    {
        return parsed == (hour, minutes);
    }
    grammar::clock(before_cores) == Some((hour, minutes))
}

enum Amount {
    Whole(u128),
    Decimal(u128, String),
}

impl Amount {
    fn whole(self) -> Option<u128> {
        match self {
            Self::Whole(value) => Some(value),
            Self::Decimal(..) => None,
        }
    }
}

fn parse_amount(cores: &[&str]) -> Option<Amount> {
    if let Some(number) = Number::parse(cores) {
        if let Some(value) = number.whole_value() {
            return Some(Amount::Whole(value));
        }
        if let Some((whole, frac)) = number.decimal_parts() {
            return Some(Amount::Decimal(whole, frac.to_owned()));
        }
    }
    if cores.len() == 1 {
        match parse_plain(cores[0])? {
            Plain::Integer { value, .. } => return Some(Amount::Whole(value)),
            Plain::Decimal { whole, fraction } => return Some(Amount::Decimal(whole, fraction)),
            Plain::Digits(_) | Plain::Dotted(_) => {}
        }
    }
    None
}

/// The start of a number phrase in `0..len` that strictly straddles `split`.
/// Returns `None` when `split` does not divide a phrase or exceeds `12` words.
pub(in crate::transcription) fn split_number_start<'a>(
    len: usize,
    split: usize,
    word_at: impl Fn(usize) -> &'a str,
) -> Option<usize> {
    if split == 0 || split >= len {
        return None;
    }
    let next_raw = word_at(split);
    let next_parts = Parts::of(next_raw);
    if !next_parts.lead.is_empty() || !can_continue_number_phrase(&next_parts, next_raw) {
        return None;
    }
    let prev_raw = word_at(split - 1);
    let prev_parts = Parts::of(prev_raw);
    if !prev_parts.trail.is_empty() || !can_precede_split(&prev_parts) {
        return None;
    }
    let scan_end = (split + MAX_NUMBER_PHRASE_WORDS).min(len);
    let parts: Vec<Parts<'a>> = (0..scan_end).map(|i| Parts::of(word_at(i))).collect();
    let mut index = 0;
    while index < split {
        let Some(end) = phrase_end(&word_at, &parts, index) else {
            index += 1;
            continue;
        };
        if index < split && split < end {
            return (split - index <= MAX_NUMBER_PHRASE_WORDS).then_some(index);
        }
        index = end;
    }
    None
}

/// The start of a multi-word spoken number phrase reaching the end of `0..len`,
/// or `None` when the sequence does not end in a multi-word number phrase.
pub(in crate::transcription) fn trailing_number_start<'a>(
    len: usize,
    word_at: impl Fn(usize) -> &'a str,
) -> Option<usize> {
    if len < 2 {
        return None;
    }
    let last_raw = word_at(len - 1);
    let last_parts = Parts::of(last_raw);
    if !can_continue_number_phrase(&last_parts, last_raw) {
        return None;
    }
    let parts: Vec<Parts<'a>> = (0..len).map(|i| Parts::of(word_at(i))).collect();
    let mut index = 0;
    while index < len {
        let Some(end) = phrase_end(&word_at, &parts, index) else {
            index += 1;
            continue;
        };
        if end == len && len - index >= 2 {
            return (len - index <= MAX_NUMBER_PHRASE_WORDS).then_some(index);
        }
        index = end;
    }
    None
}

fn is_phrase_continuation(core: &str, heard: &str) -> bool {
    matches!(core, "point" | "and")
        || Unit::named(core).is_some()
        || Meridiem::parse(heard).is_some()
}

fn can_continue_number_phrase(parts: &Parts<'_>, raw: &str) -> bool {
    let core = parts.core.as_str();
    let heard = heard_slice(raw, parts);
    is_number_word(core)
        || is_ordinal(core)
        || is_oh(core)
        || is_written_numeric_head(core)
        || is_phrase_continuation(core, heard)
}

fn can_precede_split(parts: &Parts<'_>) -> bool {
    let core = parts.core.as_str();
    is_number_word(core)
        || is_oh(core)
        || is_written_numeric_head(core)
        || matches!(core, "point" | "and")
        || Unit::named(core) == Some(Unit::Dollar)
}

fn is_written_numeric_head(core: &str) -> bool {
    is_in_digits(core) || parse_clock_parts(core, ':').is_some() || parse_plain(core).is_some()
}

fn phrase_end<'a>(
    word_at: &impl Fn(usize) -> &'a str,
    parts: &[Parts<'_>],
    start: usize,
) -> Option<usize> {
    let first = parts[start].core.as_str();
    if is_number_word(first) {
        let mut end = advance_number_words(parts, start);
        let mut has_unit = false;
        if reads_on(parts, end - 1) {
            let next = parts[end].core.as_str();
            if Unit::named(next) == Some(Unit::Dollar) {
                end = extend_cents(parts, end + 1);
                has_unit = true;
            } else if matches!(Unit::named(next), Some(Unit::Cent | Unit::Percent))
                || spoken_meridiem_follows(word_at, parts, start, end)
            {
                end += 1;
                has_unit = true;
            }
        }
        // Two single digits alone ("one two") have no collapsed written form once closed.
        if !has_unit
            && end < parts.len()
            && end == start + 2
            && is_digit(first)
            && is_digit(parts[start + 1].core.as_str())
        {
            return Some(start + 1);
        }
        return Some(end);
    }
    if is_written_numeric_head(first) {
        if parts[start].lead == "$" && !first.contains('.') && strip_thousands(first).is_some() {
            return Some(extend_cents(parts, start + 1));
        }
        if reads_on(parts, start) {
            let next = parts[start + 1].core.as_str();
            if Unit::named(next) == Some(Unit::Dollar) {
                return Some(extend_cents(parts, start + 2));
            }
            if matches!(Unit::named(next), Some(Unit::Cent | Unit::Percent))
                || ends_on_hundred_or_scale(next)
                || written_meridiem_follows(word_at, parts, start, first)
            {
                return Some(start + 2);
            }
        }
    }
    None
}

fn spoken_meridiem_follows<'a>(
    word_at: &impl Fn(usize) -> &'a str,
    parts: &[Parts<'_>],
    start: usize,
    end: usize,
) -> bool {
    let Some((_, form)) = Meridiem::parse(heard_at(word_at, parts, end)) else {
        return false;
    };
    let len = end - start;
    if len == 0 || len > MAX_NUMBER_PHRASE_WORDS {
        return false;
    }
    let mut cores = [""; MAX_NUMBER_PHRASE_WORDS];
    for (slot, part) in cores.iter_mut().zip(&parts[start..end]) {
        *slot = part.core.as_str();
    }
    let Some((_, minutes)) = grammar::clock(&cores[..len]) else {
        return false;
    };
    form != Form::AlsoAVerb || minutes.is_some()
}

fn written_meridiem_follows<'a>(
    word_at: &impl Fn(usize) -> &'a str,
    parts: &[Parts<'_>],
    start: usize,
    digits: &str,
) -> bool {
    Meridiem::parse(heard_at(word_at, parts, start + 1)).is_some()
        && (clock::is_time(digits) || parse_clock_parts(digits, '.').is_some())
}

fn advance_number_words(parts: &[Parts<'_>], start: usize) -> usize {
    let mut last = start;
    let mut reads_digits = false;
    while reads_on(parts, last) {
        let next = parts[last + 1].core.as_str();
        if !continues(
            next,
            parts[last].core.as_str(),
            next_after(parts, last + 1),
            reads_digits,
        ) {
            break;
        }
        reads_digits |= next == "point";
        last += 1;
    }
    let mut end = last + 1;
    if reads_on(parts, last) && is_ordinal(parts[last + 1].core.as_str()) {
        let prev = parts[last].core.as_str();
        if prev == "and"
            || matches!(
                NumberWord::parse(prev),
                Some(NumberWord::Tens(_) | NumberWord::Hundred | NumberWord::Scale(_))
            )
        {
            return last + 2;
        }
    }
    while end > start + 1
        && matches!(parts[end - 1].core.as_str(), "point" | "and")
        && end < parts.len()
    {
        end -= 1;
    }
    end
}

fn extend_cents(parts: &[Parts<'_>], after_dollars: usize) -> usize {
    if !reads_on(parts, after_dollars - 1) {
        return after_dollars;
    }
    let mut cursor = after_dollars;
    if parts[cursor].core == "and" {
        if cursor + 1 == parts.len() {
            return cursor + 1;
        }
        if !reads_on(parts, cursor) {
            return after_dollars;
        }
        cursor += 1;
    }
    let num_end = if is_number_word(parts[cursor].core.as_str()) {
        advance_number_words(parts, cursor)
    } else if is_ascii_digits(parts[cursor].core.as_str()) {
        cursor + 1
    } else {
        return after_dollars;
    };
    if reads_on(parts, num_end - 1) && Unit::named(parts[num_end].core.as_str()) == Some(Unit::Cent)
    {
        num_end + 1
    } else if num_end == parts.len() {
        num_end
    } else {
        after_dollars
    }
}

fn reads_on(parts: &[Parts<'_>], last: usize) -> bool {
    last + 1 < parts.len() && parts[last].trail.is_empty() && parts[last + 1].lead.is_empty()
}

fn next_after<'a>(parts: &'a [Parts<'_>], index: usize) -> Next<'a> {
    if reads_on(parts, index) {
        Next::Word(parts[index + 1].core.as_str())
    } else if index + 1 == parts.len() {
        Next::End
    } else {
        Next::Stop
    }
}

fn heard_at<'a>(word_at: &impl Fn(usize) -> &'a str, parts: &[Parts<'_>], index: usize) -> &'a str {
    heard_slice(word_at(index), &parts[index])
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{SpokenWords, WrittenNumber, split_number_start};

    fn spoken<'a>(words: &[&'a str]) -> SpokenWords<'a> {
        SpokenWords::from_words(words.iter().copied())
    }

    #[rstest]
    #[case::year("2025", &["twenty", "twenty", "five", "and", "left"], 3)]
    #[case::year_hyphenated("2024", &["twenty", "twenty-four", "we"], 2)]
    #[case::year_counted("2003", &["two", "thousand", "and", "three", "then"], 4)]
    #[case::dollars_and_cents(
        "$24.50.",
        &["twenty", "four", "dollars", "and", "fifty", "cents", "now"],
        6
    )]
    #[case::dollars_thousands(
        "$2,400",
        &["two", "thousand", "four", "hundred", "dollars", "a", "month"],
        5
    )]
    #[case::dollars_whole("$20", &["twenty", "dollars", "to"], 2)]
    #[case::dollars_from_digits("$24", &["24", "dollars", "now"], 2)]
    #[case::cents_only("$0.25", &["twenty", "five", "cents", "each"], 3)]
    #[case::dot_clock("7.45", &["seven", "forty", "five", "so"], 3)]
    #[case::colon_clock("3:30", &["three", "thirty", "to"], 2)]
    #[case::phone_digits(
        "5551234",
        &["five", "five", "five", "one", "two", "three", "four", "when"],
        7
    )]
    #[case::hyphenated_phone(
        "555-1234",
        &["five", "five", "five", "one", "two", "three", "four", "when"],
        7
    )]
    #[case::hundreds_with_and("123", &["one", "hundred", "and", "twenty", "three", "units"], 5)]
    #[case::oh_digits("404", &["four", "oh", "four", "on"], 3)]
    #[case::hundreds_no_and("404", &["four", "hundred", "four", "on"], 3)]
    #[case::flight_digits("817", &["eight", "seventeen", "lands"], 2)]
    #[case::decimal("1.2", &["one", "point", "two", "million"], 3)]
    #[case::decimal_larger("30.5", &["thirty", "point", "five", "kg"], 3)]
    #[case::dotted_version("2.4.0", &["two", "point", "four", "point", "zero", "ships"], 5)]
    #[case::ordinal_single("15th", &["fifteenth", "of", "May"], 1)]
    #[case::ordinal_compound("21st", &["twenty", "first", "two"], 2)]
    #[case::meridiem_word("9am.", &["nine", "am", "tomorrow"], 2)]
    #[case::meridiem_dotted("9am", &["nine", "a.m.", "tomorrow"], 2)]
    #[case::meridiem_digit("9am", &["9", "AM", "tomorrow"], 2)]
    #[case::percent("5%", &["five", "percent", "more"], 2)]
    #[case::tens("36", &["thirty", "six", "people"], 2)]
    #[case::single_tens("30", &["thirty", "days"], 1)]
    #[case::hyphenated_number("twenty-four", &["twenty", "four", "dollars"], 2)]
    #[case::hyphenated_ordinal("twenty-first", &["twenty", "first", "of"], 2)]
    #[case::commas_dropped("$2,400", &["$2400", "a"], 1)]
    #[case::opening_paren_dollars("$20", &["(20", "dollars)", "now"], 2)]
    #[case::millions_plain("2,000,000", &["two", "million", "users"], 2)]
    #[case::millions_dollars("$2,000,000", &["two", "million", "dollars", "each"], 3)]
    #[case::millions_percent("1,000,000%", &["one", "million", "percent", "sure"], 3)]
    #[case::dollars_sign_and_cents("$20.50", &["$20", "and", "fifty", "cents", "now"], 4)]
    #[case::dollars_sign_cents_no_and("$20.50", &["$20", "fifty", "cents", "now"], 3)]
    #[case::dollars_zero_cents("$24", &["24.00", "dollars", "now"], 2)]
    fn a_written_number_matches_its_spoken_words(
        #[case] written: &str,
        #[case] words: &[&str],
        #[case] count: usize,
    ) {
        let parsed = WrittenNumber::parse(written).expect("written number parses");
        assert_eq!(parsed.said_in(&spoken(words), 0), Some(count));
    }

    #[rstest]
    #[case::dot_and_colon_meridiem("9.30am", "9:30am", true)]
    #[case::hyphenated_number("twenty-one", "21", true)]
    #[case::hyphenated_ordinal("twenty-first", "21st", true)]
    #[case::dollars_with_and_without_zero_cents("$20", "$20.00", true)]
    #[case::word_tens("30", "thirty", true)]
    #[case::word_ordinal("15th", "fifteenth", true)]
    #[case::negative_word_does_not_match("20", "-twenty", false)]
    #[case::different_value("30", "twenty", false)]
    #[case::plain_word("30", "days", false)]
    fn a_written_number_matches_a_single_word_or_not(
        #[case] written: &str,
        #[case] other: &str,
        #[case] matches: bool,
    ) {
        let parsed = WrittenNumber::parse(written).expect("written number parses");
        assert_eq!(parsed.said_by(&spoken(&[other]), 0), matches);
    }

    #[rstest]
    #[case::sentence_end_inside("23", &["twenty.", "Three", "next"])]
    #[case::comma_inside("23", &["twenty,", "three"])]
    #[case::two_digits_alone("12", &["one", "two"])]
    #[case::plain_number_does_not_eat_dollars("20", &["twenty", "dollars"])]
    #[case::wrong_ordinal_suffix("21th", &["twenty", "first"])]
    #[case::overflow_digits("99999999999999999999999999999999999999999", &["one"])]
    #[case::three_decimal_dollars("$24", &["24.125", "dollars"])]
    #[case::three_spoken_decimal_dollars("$24", &["twenty", "four", "point", "five", "five", "five", "dollars"])]
    #[case::signed_dollars("$20", &["-20", "dollars"])]
    #[case::dollar_before_meridiem("9am", &["$9", "am"])]
    #[case::dollar_before_percent("20%", &["$20", "percent"])]
    fn boundaries_and_mismatches_do_not_match(#[case] written: &str, #[case] words: &[&str]) {
        let matched = WrittenNumber::parse(written).and_then(|n| n.said_in(&spoken(words), 0));
        if written == "20" {
            // "20" matches "twenty" alone, never swallowing "dollars".
            assert_eq!(matched, Some(1));
        } else {
            assert_eq!(matched, None);
        }
    }

    #[rstest]
    #[case::year(&["In", "twenty", "twenty", "four", "we"], 2, Some(1))]
    #[case::clock(&["leaves", "at", "seven", "forty", "five", "so"], 4, Some(2))]
    #[case::dollars(&["came", "to", "twenty", "four", "dollars."], 4, Some(2))]
    #[case::dollars_and_cents(&["came", "to", "twenty", "four", "dollars", "and", "fifty", "cents"], 5, Some(2))]
    #[case::dollars_and_open_cents(&["came", "to", "twenty", "four", "dollars", "and", "fifty"], 5, Some(2))]
    #[case::thousands_dollars(&["to", "two", "thousand", "four", "hundred", "dollars."], 5, Some(1))]
    #[case::phone(&["at", "five", "five", "five", "one", "two", "three", "four."], 3, Some(1))]
    #[case::oh_digits(&["is", "four", "oh", "four."], 2, Some(1))]
    #[case::decimal(&["Version", "two", "point", "three"], 2, Some(1))]
    #[case::decimal_open_point(&["Version", "two", "point"], 2, Some(1))]
    #[case::compound_ordinal(&["on", "March", "twenty", "first"], 3, Some(2))]
    #[case::meridiem_capitals(&["at", "nine", "AM"], 2, Some(1))]
    #[case::meridiem_with_minutes(&["at", "nine", "thirty", "am"], 3, Some(1))]
    #[case::meridiem_colon_clock(&["at", "9:30", "am"], 2, Some(1))]
    #[case::percent(&["up", "five", "percent"], 2, Some(1))]
    #[case::written_digits_dollars(&["to", "24", "dollars"], 2, Some(1))]
    #[case::comma_digits_dollars(&["to", "2,400", "dollars"], 2, Some(1))]
    #[case::comma_dollar_sign_cents(&["to", "$2,400", "and", "fifty", "cents"], 3, Some(1))]
    #[case::comma_percent(&["up", "1,000", "percent"], 2, Some(1))]
    #[case::written_scale(&["reached", "1.2", "million"], 2, Some(1))]
    #[case::open_two_single_digits(&["Call", "me", "at", "five", "five"], 4, Some(3))]
    #[case::provisional_period_oh(&["room", "is", "four", "oh."], 3, Some(2))]
    #[case::closed_number(&["In", "twenty", "twenty", "four", "we"], 4, None)]
    #[case::at_end(&["one", "two", "three", "four"], 4, None)]
    #[case::sentence_end(&["say", "twenty.", "Three", "next"], 2, None)]
    #[case::comma_break(&["one,", "two", "three"], 1, None)]
    #[case::prose_and(&["bought", "twenty", "and", "left"], 2, None)]
    #[case::hundred_and_prose(&["one", "hundred", "and", "left"], 2, None)]
    #[case::dollars_then_prose(&["five", "dollars", "and", "twenty", "people"], 2, None)]
    #[case::points_plural(&["forty", "two", "points", "in"], 2, None)]
    #[case::oh_prose(&["ten", "oh", "my"], 1, None)]
    #[case::verb_am_prose(&["which", "one", "am", "I"], 2, None)]
    #[case::invalid_hour_meridiem(&["at", "twenty", "am"], 2, None)]
    #[case::no_one_knows(&["no", "one", "knows"], 2, None)]
    #[case::two_single_digits(&["a", "one", "two", "punch"], 2, None)]
    fn split_number_start_finds_only_split_number_phrases(
        #[case] words: &[&str],
        #[case] split: usize,
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(
            split_number_start(words.len(), split, |i| words[i]),
            expected
        );
    }

    #[test]
    fn split_number_start_bounds_holdback_length() {
        let long = vec!["five"; 15];
        assert_eq!(split_number_start(long.len(), 12, |i| long[i]), Some(0));
        assert_eq!(split_number_start(long.len(), 13, |i| long[i]), None);
    }
}
