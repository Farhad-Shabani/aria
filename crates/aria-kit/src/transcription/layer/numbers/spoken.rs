use super::super::claim::Parts;
use super::super::number_words::{
    Next, NumberWord, compound_ordinal, continues, ends_on_hundred_or_scale, is_digit,
    is_number_word, is_oh, is_ordinal, ordinal_value,
};
use super::super::spoken_parts::{CLOSE_MARKS, OPEN_MARKS};
use super::clock::{Form, Meridiem};
use super::grammar::{self, Number};
use super::is_in_digits;
use super::unit::Unit;

/// Bounds lookahead when matching written numbers and holdback when keeping
/// number phrases whole.
const MAX_NUMBER_PHRASE_WORDS: usize = 12;

fn closes(character: char) -> bool {
    character == '.' || CLOSE_MARKS.contains(&character)
}

/// Pre-tokenized spoken words for matching [`WrittenNumber`] values against a
/// word slice without repeated parsing.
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
                    has_sign_lead: parts.lead.chars().any(|c| !OPEN_MARKS.contains(&c)),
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
        if !raw.bytes().any(|b| b.is_ascii_digit()) {
            return raw
                .contains('-')
                .then(|| parse_hyphenated_word(raw))
                .flatten()
                .map(|kind| Self { kind });
        }
        let kind = parse_dollars(raw)
            .or_else(|| parse_percent(raw))
            .or_else(|| parse_meridiem_time(raw))
            .or_else(|| parse_ordinal(raw))
            .or_else(|| {
                parse_clock_parts(raw, ':').map(|(hour, minutes)| Kind::Clock { hour, minutes })
            })
            .or_else(|| parse_plain(raw).map(Kind::Plain))?;
        Some(Self { kind })
    }

    /// Parses each word into a [`WrittenNumber`], returning `None` without
    /// allocating when no word contains a written number.
    pub(in crate::transcription) fn parse_all<'a>(
        words: impl IntoIterator<Item = &'a str>,
    ) -> Option<Vec<Option<Self>>> {
        let mut parsed: Option<Vec<Option<Self>>> = None;
        let mut seen = 0;
        for word in words {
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

fn heard_slice<'a>(raw: &'a str, parts: &Parts<'_>) -> &'a str {
    &raw[parts.lead.len()..raw.len() - parts.trail.len()]
}

fn trim_outer_marks(word: &str) -> &str {
    word.trim_start_matches(OPEN_MARKS).trim_end_matches(closes)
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
    let (whole_str, cents) = match body.split_once('.') {
        Some((whole_str, frac_str)) => (whole_str, Some(parse_cents_fraction(frac_str)?)),
        None => (body, None),
    };
    let whole = strip_thousands(whole_str)?.parse::<u128>().ok()?;
    Some(Kind::Dollars { whole, cents })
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
            if parse_mixed_amount(cores).and_then(Amount::whole) == Some(*value) {
                return true;
            }
            digits.len() >= 3 && grammar::digits(cores).as_deref() == Some(digits.as_str())
        }
        Plain::Digits(digits) => grammar::digits(cores).as_deref() == Some(digits.as_str()),
        Plain::Decimal { whole, fraction } => {
            if let Some(number) = Number::parse(cores)
                && number.decimal_parts() == Some((*whole, fraction.as_str()))
            {
                return true;
            }
            if matches!(
                parse_mixed_amount(cores),
                Some(Amount::Decimal(parsed_whole, parsed_fraction))
                    if parsed_whole == *whole && parsed_fraction == *fraction
            ) {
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
            let expected_cents = u128::from(cents.unwrap_or(0));
            let matches_cent_tail = |rest: &[&str]| {
                let cent_words = rest.strip_prefix(&["and"]).unwrap_or(rest);
                parse_amount(cent_words)
                    .and_then(Amount::whole)
                    .is_some_and(|value| value < 100 && value == expected_cents)
            };
            if let Some(WrittenNumber {
                kind:
                    Kind::Dollars {
                        whole: lead_whole,
                        cents: None,
                    },
            }) = &words[0].written
            {
                return *lead_whole == whole && matches_cent_tail(&before[1..]);
            }
            if let Some(dollar_at) = before
                .iter()
                .position(|word| Unit::named(word) == Some(Unit::Dollar))
            {
                let dollars = parse_amount(&before[..dollar_at]).and_then(Amount::whole);
                return dollars == Some(whole) && matches_cent_tail(&before[dollar_at + 1..]);
            }
            whole == 0
                && cents.is_some_and(|c| {
                    parse_amount(before).and_then(Amount::whole) == Some(u128::from(c))
                })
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
    parse_amount_with_step(cores).map(|(amount, _)| amount)
}

fn parse_amount_with_step(cores: &[&str]) -> Option<(Amount, u128)> {
    if let Some(number) = Number::parse(cores) {
        if let Some(value) = number.whole_value() {
            let step = cores
                .last()
                .copied()
                .and_then(|word| match NumberWord::parse(word)? {
                    NumberWord::Tens(_) => Some(10),
                    NumberWord::Hundred => Some(100),
                    NumberWord::Scale(scale) => Some(scale.value),
                    _ => None,
                })
                .unwrap_or(1);
            return Some((Amount::Whole(value), step));
        }
        if let Some((whole, frac)) = number.decimal_parts() {
            return Some((Amount::Decimal(whole, frac.to_owned()), 1));
        }
    }
    if cores.len() == 1 {
        match parse_plain(cores[0])? {
            Plain::Integer { value, .. } => {
                return Some((Amount::Whole(value), integer_step(value)));
            }
            Plain::Decimal { whole, fraction } => {
                return Some((Amount::Decimal(whole, fraction), 1));
            }
            Plain::Digits(_) | Plain::Dotted(_) => {}
        }
    }
    parse_mixed_amount_with_step(cores)
}

fn parse_mixed_amount(cores: &[&str]) -> Option<Amount> {
    parse_mixed_amount_with_step(cores).map(|(amount, _)| amount)
}

fn parse_mixed_amount_with_step(cores: &[&str]) -> Option<(Amount, u128)> {
    if cores.len() < 2 {
        return None;
    }
    match parse_plain(cores[0])? {
        Plain::Integer { value, .. } => {
            if cores[1] == "point" {
                let tail = &cores[2..];
                if tail.len() == 1 && is_ascii_digits(tail[0]) {
                    return Some((Amount::Decimal(value, tail[0].to_owned()), 1));
                }
                return grammar::digits(tail).map(|frac| (Amount::Decimal(value, frac), 1));
            }
            let scale = scale_value(cores[1])?;
            if scale == 100 && !(1..100).contains(&value) {
                return None;
            }
            let base = value.checked_mul(scale)?;
            let rest = &cores[2..];
            if rest.is_empty() {
                return Some((Amount::Whole(base), scale));
            }
            let tail = rest.strip_prefix(&["and"]).unwrap_or(rest);
            if tail.is_empty() {
                return None;
            }
            let (amount, tail_step) = parse_amount_with_step(tail)?;
            let add = amount.whole()?;
            (add < scale)
                .then(|| base.checked_add(add))
                .flatten()
                .map(|total| (Amount::Whole(total), tail_step))
        }
        Plain::Decimal { whole, fraction } if cores.len() == 2 => {
            let NumberWord::Scale(scale) = NumberWord::parse(cores[1])? else {
                return None;
            };
            let places = u32::try_from(fraction.len()).ok()?;
            let divisor = 10u128.checked_pow(places)?;
            if scale.value % divisor != 0 {
                return None;
            }
            let step = scale.value / divisor;
            let frac_value = fraction.parse::<u128>().ok()?;
            let whole_part = whole.checked_mul(scale.value)?;
            let frac_part = frac_value.checked_mul(step)?;
            whole_part
                .checked_add(frac_part)
                .map(|total| (Amount::Whole(total), step))
        }
        _ => None,
    }
}

fn integer_step(value: u128) -> u128 {
    if value == 0 {
        return 1;
    }
    let mut scale = 1_000_u128;
    let mut step = 1_u128;
    while value.is_multiple_of(scale) {
        step = scale;
        let Some(next) = scale.checked_mul(1_000) else {
            break;
        };
        scale = next;
    }
    if step > 1 {
        return step;
    }
    if value.is_multiple_of(100) {
        100
    } else if value.is_multiple_of(10) && value % 100 >= 20 {
        10
    } else {
        1
    }
}

fn cents_extends_fraction(fraction: &str, cents: u8) -> bool {
    if !is_ascii_digits(fraction) {
        return false;
    }
    match fraction.len() {
        1 => fraction
            .parse::<u8>()
            .ok()
            .and_then(|d| d.checked_mul(10))
            .is_some_and(|lo| (lo..lo + 10).contains(&cents)),
        2 => fraction.parse::<u8>().ok() == Some(cents),
        _ => false,
    }
}

fn has_dollar_lead(lead: &str) -> bool {
    lead.trim_start_matches(OPEN_MARKS) == "$"
}

fn scale_value(word: &str) -> Option<u128> {
    match NumberWord::parse(word)? {
        NumberWord::Hundred => Some(100),
        NumberWord::Scale(scale) => Some(scale.value),
        _ => None,
    }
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
        if split < end {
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

pub(in crate::transcription) fn open_number_start<'a>(
    len: usize,
    word_at: impl Fn(usize) -> &'a str,
) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let last_raw = word_at(len - 1);
    let last_parts = Parts::of(last_raw);
    if !last_parts.trail.chars().all(closes) {
        return None;
    }
    let trailing_written = is_open_written_number(last_raw);
    if !trailing_written && !can_precede_split(&last_parts) {
        return None;
    }
    let mut suffix = vec![last_parts];
    let mut from = len - 1;
    while from > 0 && suffix.last().is_some_and(|part| part.lead.is_empty()) {
        let raw = word_at(from - 1);
        let parts = Parts::of(raw);
        if !parts.trail.is_empty() || !can_continue_number_phrase(&parts, raw) {
            break;
        }
        suffix.push(parts);
        from -= 1;
    }
    suffix.reverse();
    let slice_word = |i: usize| word_at(from + i);
    let mut index = 0;
    while index < suffix.len() {
        if !is_written_numeric_head(suffix[index].core.as_str()) {
            index += 1;
            continue;
        }
        let Some(end) = phrase_end(&slice_word, &suffix, index) else {
            index += 1;
            continue;
        };
        if end == suffix.len() {
            return (suffix.len() - index <= MAX_NUMBER_PHRASE_WORDS).then_some(from + index);
        }
        index = end;
    }
    trailing_written.then_some(len - 1)
}

pub(in crate::transcription) fn is_number_prefix(tail: &[&str], joined: &str) -> bool {
    if tail.is_empty() {
        return false;
    }
    let parts: Vec<Parts<'_>> = tail.iter().map(|word| Parts::of(word)).collect();
    if tail.len() == 1 {
        if !is_number_word(&parts[0].core) && !is_open_written_number(tail[0]) {
            return false;
        }
    } else if trailing_number_start(tail.len(), |i| tail[i]) != Some(0) {
        return false;
    }
    let Some(written) = WrittenNumber::parse(joined) else {
        return false;
    };
    let cores: Vec<&str> = parts.iter().map(|part| part.core.as_str()).collect();
    let (base_parts, base_cores, trailing) = match cores.last().copied() {
        Some(connector @ ("point" | "and")) => (
            &parts[..parts.len() - 1],
            &cores[..cores.len() - 1],
            Some(connector),
        ),
        _ => (&parts[..], &cores[..], None),
    };
    if base_cores.is_empty() {
        return false;
    }
    if trailing == Some("point") {
        let Some(whole) = parse_amount(base_cores).and_then(Amount::whole) else {
            return false;
        };
        return match written.kind {
            Kind::Plain(Plain::Decimal { whole: w, .. })
            | Kind::Percent(Plain::Decimal { whole: w, .. })
            | Kind::Dollars {
                whole: w,
                cents: Some(_),
            } => w == whole,
            Kind::Plain(Plain::Dotted(ref text)) => {
                text.split('.')
                    .next()
                    .and_then(|head| head.parse::<u128>().ok())
                    == Some(whole)
            }
            _ => false,
        };
    }
    let dollar_lead = has_dollar_lead(base_parts[0].lead);
    let dollar_at = base_cores
        .iter()
        .position(|core| Unit::named(core) == Some(Unit::Dollar));
    if dollar_lead || dollar_at.is_some() {
        if dollar_lead
            && base_cores.len() >= 2
            && ends_on_hundred_or_scale(base_cores[1])
            && let Some((Amount::Whole(base), step)) = parse_amount_with_step(base_cores)
        {
            return match written.kind {
                Kind::Dollars { whole, .. } => {
                    extends_whole(base, step, trailing == Some("and"), whole)
                }
                _ => false,
            };
        }
        let whole = if dollar_lead {
            strip_thousands(base_cores[0]).and_then(|digits| digits.parse::<u128>().ok())
        } else {
            dollar_at.and_then(|at| parse_amount(&base_cores[..at]).and_then(Amount::whole))
        };
        let Some(whole) = whole else {
            return false;
        };
        let rest_start = dollar_at.map_or(1, |at| at + 1);
        let cents_cores = base_cores[rest_start..]
            .strip_prefix(&["and"])
            .unwrap_or(&base_cores[rest_start..]);
        let expected_cents = (!cents_cores.is_empty())
            .then(|| {
                parse_amount_with_step(cents_cores).and_then(|(amount, step)| {
                    let value = amount.whole().filter(|&c| c < 100)?;
                    Some((u8::try_from(value).ok()?, u8::try_from(step.min(100)).ok()?))
                })
            })
            .flatten();
        if !cents_cores.is_empty() && expected_cents.is_none() {
            return false;
        }
        return match written.kind {
            Kind::Dollars { whole: w, cents } if w == whole => match (expected_cents, trailing) {
                (Some((lo, step)), None) => {
                    cents.is_some_and(|c| c >= lo && c < lo.saturating_add(step))
                }
                (None, Some("and")) => cents.is_some(),
                (None, None) => true,
                _ => false,
            },
            _ => false,
        };
    }
    if trailing.is_none()
        && base_cores.iter().all(|core| is_digit(core) || is_oh(core))
        && let Some(digits) = grammar::digits(base_cores)
        && let Kind::Plain(
            Plain::Digits(joined_digits)
            | Plain::Integer {
                digits: joined_digits,
                ..
            },
        ) = &written.kind
        && joined_digits.starts_with(&digits)
    {
        return true;
    }
    if trailing.is_none()
        && let Some((hour, minutes)) = grammar::clock(base_cores)
        && match written.kind {
            Kind::Clock {
                hour: h,
                minutes: m,
            } => h == hour && minutes.is_none_or(|min| min == m),
            Kind::MeridiemTime {
                hour: h,
                minutes: m,
                ..
            } => h == hour && minutes.is_none_or(|min| m == Some(min)),
            _ => false,
        }
    {
        return true;
    }
    let Some((amount, tail_scale)) = parse_amount_with_step(base_cores) else {
        return false;
    };
    match (amount, written.kind) {
        (
            Amount::Whole(base),
            Kind::Plain(Plain::Integer { value, .. }) | Kind::Dollars { whole: value, .. },
        ) => extends_whole(base, tail_scale, trailing == Some("and"), value),
        (
            Amount::Whole(base),
            Kind::Percent(Plain::Integer { value, .. })
            | Kind::Ordinal(value)
            | Kind::Plain(Plain::Decimal { whole: value, .. })
            | Kind::Percent(Plain::Decimal { whole: value, .. }),
        ) => trailing.is_none() && extends_whole(base, tail_scale, false, value),
        (
            Amount::Decimal(w, f),
            Kind::Plain(Plain::Decimal { whole, fraction })
            | Kind::Percent(Plain::Decimal { whole, fraction }),
        ) => trailing.is_none() && whole == w && fraction.starts_with(&f),
        (
            Amount::Decimal(w, f),
            Kind::Dollars {
                whole,
                cents: Some(c),
            },
        ) => trailing.is_none() && whole == w && cents_extends_fraction(&f, c),
        (Amount::Decimal(w, f), Kind::Plain(Plain::Dotted(text))) => {
            trailing.is_none() && text.starts_with(&format!("{w}.{f}."))
        }
        _ => false,
    }
}

fn extends_whole(base: u128, tail_scale: u128, needs_remainder: bool, target: u128) -> bool {
    let Some(lower) = base.checked_add(u128::from(needs_remainder)) else {
        return false;
    };
    let Some(upper) = base.checked_add(tail_scale) else {
        return false;
    };
    let range = lower..upper;
    if range.contains(&target) {
        return true;
    }
    if !needs_remainder && (13..=20).contains(&base) && target / 100 == base {
        return true;
    }
    if base >= 1_000 {
        return false;
    }
    let mut factor = 1_000_u128;
    while factor <= target {
        if range.contains(&(target / factor)) {
            return true;
        }
        let Some(next) = factor.checked_mul(1_000) else {
            break;
        };
        factor = next;
    }
    false
}

pub(in crate::transcription) fn continues_written_number(earlier: &str, later: &str) -> bool {
    let earlier_raw = trim_outer_marks(earlier);
    let later_raw = trim_outer_marks(later);
    if earlier_raw.len() >= 2 && earlier_raw.starts_with('0') && is_ascii_digits(earlier_raw) {
        if is_ascii_digits(later_raw) {
            return later_raw.starts_with(earlier_raw);
        }
        return matches!(
            WrittenNumber::parse(later_raw).map(|number| number.kind),
            Some(Kind::Plain(Plain::Digits(digits))) if digits.starts_with(earlier_raw)
        );
    }
    let (Some(earlier), Some(later)) = (
        WrittenNumber::parse(earlier_raw),
        WrittenNumber::parse(later_raw),
    ) else {
        return false;
    };
    match (earlier.kind, later.kind) {
        (Kind::Plain(Plain::Integer { value, digits }), later_kind) => {
            let step = integer_step(value);
            match later_kind {
                Kind::Plain(Plain::Integer { value: t, .. })
                | Kind::Dollars { whole: t, .. }
                | Kind::Percent(Plain::Integer { value: t, .. })
                | Kind::Ordinal(t)
                | Kind::Plain(Plain::Decimal { whole: t, .. })
                | Kind::Percent(Plain::Decimal { whole: t, .. }) => {
                    extends_whole(value, step, false, t)
                }
                Kind::Plain(Plain::Dotted(text)) => {
                    text.split('.')
                        .next()
                        .and_then(|head| head.parse::<u128>().ok())
                        == Some(value)
                }
                Kind::Clock { hour, .. } | Kind::MeridiemTime { hour, .. } => hour == value,
                Kind::Plain(Plain::Digits(other)) => other.starts_with(&digits),
                _ => false,
            }
        }
        (Kind::Plain(Plain::Digits(a)), Kind::Plain(Plain::Digits(b)))
        | (Kind::Plain(Plain::Dotted(a)), Kind::Plain(Plain::Dotted(b))) => b.starts_with(&a),
        (
            Kind::Plain(Plain::Decimal {
                whole: w1,
                fraction: f1,
            }),
            later_kind,
        ) => match later_kind {
            Kind::Plain(Plain::Decimal {
                whole: w2,
                fraction: f2,
            })
            | Kind::Percent(Plain::Decimal {
                whole: w2,
                fraction: f2,
            }) => w1 == w2 && f2.starts_with(&f1),
            Kind::Plain(Plain::Dotted(text)) => text.starts_with(&format!("{w1}.{f1}.")),
            Kind::Dollars {
                whole: w2,
                cents: Some(c2),
            } => w1 == w2 && cents_extends_fraction(&f1, c2),
            _ => false,
        },
        (
            Kind::Dollars {
                whole: w1,
                cents: None,
            },
            Kind::Dollars { whole: w2, .. },
        ) => extends_whole(w1, integer_step(w1), false, w2),
        (
            Kind::Clock {
                hour: h1,
                minutes: m1,
            },
            Kind::Clock {
                hour: h2,
                minutes: m2,
            },
        )
        | (
            Kind::Clock {
                hour: h1,
                minutes: m1,
            },
            Kind::MeridiemTime {
                hour: h2,
                minutes: Some(m2),
                ..
            },
        ) => h1 == h2 && m1 == m2,
        _ => false,
    }
}

fn is_open_written_number(word: &str) -> bool {
    let raw = trim_outer_marks(word);
    if !raw.bytes().any(|b| b.is_ascii_digit()) {
        return false;
    }
    if is_ascii_digits(raw) {
        return true;
    }
    matches!(
        WrittenNumber::parse(raw).map(|number| number.kind),
        Some(Kind::Plain(_) | Kind::Dollars { cents: None, .. } | Kind::Clock { .. })
    )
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
        let dollar_lead = has_dollar_lead(parts[start].lead);
        let scaled_next =
            reads_on(parts, start) && ends_on_hundred_or_scale(parts[start + 1].core.as_str());
        if dollar_lead && !scaled_next && !first.contains('.') && strip_thousands(first).is_some() {
            return Some(extend_cents(parts, start + 1));
        }
        if reads_on(parts, start) {
            let next = parts[start + 1].core.as_str();
            if !dollar_lead && Unit::named(next) == Some(Unit::Dollar) {
                return Some(extend_cents(parts, start + 2));
            }
            if next == "point" && !first.contains('.') && strip_thousands(first).is_some() {
                return advance_written_decimal(parts, start + 1);
            }
            if scaled_next && can_precede_scale(first, next) {
                let mut end = advance_number_words(parts, start + 1);
                loop {
                    let before = end;
                    if reads_on(parts, end - 1) && is_ascii_digits(parts[end].core.as_str()) {
                        end += 1;
                    } else if reads_on(parts, end - 1)
                        && parts[end].core == "and"
                        && reads_on(parts, end)
                        && is_ascii_digits(parts[end + 1].core.as_str())
                    {
                        end += 2;
                    }
                    if end > before
                        && reads_on(parts, end - 1)
                        && ends_on_hundred_or_scale(parts[end].core.as_str())
                        && can_precede_scale(parts[end - 1].core.as_str(), parts[end].core.as_str())
                    {
                        end = advance_number_words(parts, end);
                        continue;
                    }
                    break;
                }
                if reads_on(parts, end - 1) {
                    let unit = parts[end].core.as_str();
                    if !dollar_lead && Unit::named(unit) == Some(Unit::Dollar) {
                        return Some(extend_cents(parts, end + 1));
                    }
                    if matches!(Unit::named(unit), Some(Unit::Cent | Unit::Percent)) {
                        return Some(end + 1);
                    }
                }
                return Some(end);
            }
            if matches!(Unit::named(next), Some(Unit::Cent | Unit::Percent))
                || (Meridiem::parse(heard_slice(word_at(start + 1), &parts[start + 1])).is_some()
                    && parse_clock_or_hour(first).is_some())
            {
                return Some(start + 2);
            }
        }
    }
    None
}

fn can_precede_scale(first: &str, scale: &str) -> bool {
    match parse_plain(first) {
        Some(Plain::Integer { value, .. }) => scale != "hundred" || (1..100).contains(&value),
        Some(Plain::Decimal { .. }) => {
            matches!(NumberWord::parse(scale), Some(NumberWord::Scale(_)))
        }
        _ => false,
    }
}

fn advance_written_decimal(parts: &[Parts<'_>], point: usize) -> Option<usize> {
    if point + 1 == parts.len() {
        return Some(point + 1);
    }
    if !reads_on(parts, point) {
        return None;
    }
    let next = parts[point + 1].core.as_str();
    if is_ascii_digits(next) {
        return Some(point + 2);
    }
    if !is_number_word(next) && !is_oh(next) {
        return None;
    }
    let mut last = point + 1;
    while reads_on(parts, last) {
        let word = parts[last + 1].core.as_str();
        if !continues(
            word,
            parts[last].core.as_str(),
            next_after(parts, last + 1),
            true,
        ) {
            break;
        }
        last += 1;
    }
    Some(last + 1)
}

fn spoken_meridiem_follows<'a>(
    word_at: &impl Fn(usize) -> &'a str,
    parts: &[Parts<'_>],
    start: usize,
    end: usize,
) -> bool {
    let Some((_, form)) = Meridiem::parse(heard_slice(word_at(end), &parts[end])) else {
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

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::{
        SpokenWords, WrittenNumber, continues_written_number, is_number_prefix, open_number_start,
        split_number_start,
    };

    fn spoken<'a>(words: &[&'a str]) -> SpokenWords<'a> {
        SpokenWords::from_words(words.iter().copied())
    }

    #[rstest]
    #[case("20؟")]
    #[case("20،")]
    #[case("«20»")]
    fn a_number_is_read_inside_persian_marks(#[case] written: &str) {
        let number = WrittenNumber::parse(written).expect("the marks are not the number");

        assert_eq!(number.said_in(&spoken(&["twenty"]), 0), Some(1));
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
    #[case::oh_digits("404", &["four", "oh", "four", "on"], 3)]
    #[case::decimal("1.2", &["one", "point", "two", "million"], 3)]
    #[case::dotted_version("2.4.0", &["two", "point", "four", "point", "zero", "ships"], 5)]
    #[case::ordinal_single("15th", &["fifteenth", "of", "May"], 1)]
    #[case::ordinal_compound("21st", &["twenty", "first", "two"], 2)]
    #[case::meridiem_word("9am.", &["nine", "am", "tomorrow"], 2)]
    #[case::meridiem_dotted("9am", &["nine", "a.m.", "tomorrow"], 2)]
    #[case::meridiem_digit("9am", &["9", "AM", "tomorrow"], 2)]
    #[case::percent("5%", &["five", "percent", "more"], 2)]
    #[case::plain_number_does_not_eat_dollars("20", &["twenty", "dollars"], 1)]
    #[case::hyphenated_number("twenty-four", &["twenty", "four", "dollars"], 2)]
    #[case::hyphenated_ordinal("twenty-first", &["twenty", "first", "of"], 2)]
    #[case::commas_dropped("$2,400", &["$2400", "a"], 1)]
    #[case::opening_paren_dollars("$20", &["(20", "dollars)", "now"], 2)]
    #[case::millions_plain("2,000,000", &["two", "million", "users"], 2)]
    #[case::millions_dollars("$2,000,000", &["two", "million", "dollars", "each"], 3)]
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
    #[case::two_digits_alone("12", &["one", "two"])]
    #[case::wrong_ordinal_suffix("21th", &["twenty", "first"])]
    #[case::overflow_digits("99999999999999999999999999999999999999999", &["one"])]
    #[case::three_decimal_dollars("$24", &["24.125", "dollars"])]
    #[case::signed_dollars("$20", &["-20", "dollars"])]
    #[case::dollar_before_meridiem("9am", &["$9", "am"])]
    #[case::over_hundred_before_hundred("20,000", &["200", "hundred"])]
    fn boundaries_and_mismatches_do_not_match(#[case] written: &str, #[case] words: &[&str]) {
        let matched = WrittenNumber::parse(written).and_then(|n| n.said_in(&spoken(words), 0));
        assert_eq!(matched, None);
    }

    #[rstest]
    #[case::year(&["In", "twenty", "twenty", "four", "we"], 2, Some(1))]
    #[case::dollars(&["came", "to", "twenty", "four", "dollars."], 4, Some(2))]
    #[case::dollars_and_cents(&["came", "to", "twenty", "four", "dollars", "and", "fifty", "cents"], 5, Some(2))]
    #[case::dollars_and_open_cents(&["came", "to", "twenty", "four", "dollars", "and", "fifty"], 5, Some(2))]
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
    #[case::prose_and(&["bought", "twenty", "and", "left"], 2, None)]
    #[case::hundred_and_prose(&["one", "hundred", "and", "left"], 2, None)]
    #[case::dollars_then_prose(&["five", "dollars", "and", "twenty", "people"], 2, None)]
    #[case::oh_prose(&["ten", "oh", "my"], 1, None)]
    #[case::verb_am_prose(&["which", "one", "am", "I"], 2, None)]
    #[case::invalid_hour_meridiem(&["at", "twenty", "am"], 2, None)]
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

    #[rstest]
    #[case::whole_dollars(&["rated", "at", "$250,000."], Some(2))]
    #[case::clock_without_meridiem(&["at", "9:30."], Some(1))]
    #[case::written_scale(&["at", "200", "thousand"], Some(1))]
    #[case::written_scale_and(&["at", "200", "thousand", "and"], Some(1))]
    #[case::written_point(&["version", "2", "point"], Some(1))]
    #[case::leading_zero_pair(&["zip", "02"], Some(1))]
    #[case::written_scale_prose_after_and(&["at", "200", "thousand", "and", "left"], None)]
    #[case::written_dollars_and_digits(&["came", "to", "20", "dollars", "and", "50"], Some(2))]
    #[case::multi_scale(&["at", "2", "million", "500", "thousand"], Some(1))]
    #[case::parenthesized_dollar(&["at", "($20", "and", "50"], Some(1))]
    #[case::invalid_hundred_head(&["cost", "200", "hundred"], None)]
    #[case::invalid_clock_scale(&["at", "9:30", "thousand"], None)]
    #[case::after_sentence_period(&["say", "20.", "30"], Some(2))]
    #[case::percent_closed(&["up", "50%."], None)]
    #[case::meridiem_closed(&["at", "9:30pm."], None)]
    #[case::dollars_with_cents_closed(&["cost", "$250.50."], None)]
    #[case::written_percent_closed(&["up", "50", "percent"], None)]
    #[case::spoken_phrase_not_held(&["rated", "at", "two", "hundred", "and"], None)]
    fn open_number_start_finds_only_open_written_numbers(
        #[case] words: &[&str],
        #[case] expected: Option<usize>,
    ) {
        assert_eq!(open_number_start(words.len(), |i| words[i]), expected);
    }

    #[test]
    fn open_number_start_bounds_holdback_length() {
        let mut twelve = vec!["$20", "and"];
        twelve.extend(std::iter::repeat_n("five", 10));
        let mut thirteen = vec!["$20", "and"];
        thirteen.extend(std::iter::repeat_n("five", 11));
        assert_eq!(open_number_start(twelve.len(), |i| twelve[i]), Some(0));
        assert_eq!(open_number_start(thirteen.len(), |i| thirteen[i]), None);
    }

    #[rstest]
    #[case::hundreds_to_tens("200.", "250.", true)]
    #[case::hundreds_to_dollars_thousands("200", "$250,000", true)]
    #[case::dollars_to_thousands("$200", "$250,000", true)]
    #[case::clock_to_meridiem("9:30", "9:30pm", true)]
    #[case::decimal_to_dollars("2.5", "$2.55", true)]
    #[case::leading_zero_code("02", "02139", true)]
    #[case::drops_dollar_sign("$200", "200", false)]
    #[case::shrinks_to_decimal("200", "$2.50", false)]
    #[case::decimal_to_integer("2.5", "250", false)]
    #[case::clock_minutes_changed("9:30", "9:39", false)]
    #[case::clock_to_integer("9:30", "930", false)]
    #[case::invalid_scale_jump("100", "1,999", false)]
    #[case::thousand_jump("1,000", "19,999", false)]
    #[case::tens_to_hundreds("20", "299", false)]
    fn continues_written_number_preserves_kind_and_place_value(
        #[case] earlier: &str,
        #[case] later: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(continues_written_number(earlier, later), expected);
    }

    #[rstest]
    #[case::dollar_million(&["$2", "million"], "$2,000,000", true)]
    #[case::dollar_decimal_million(&["$1.2", "million"], "$1,250,000", true)]
    #[case::parenthesized_dollar_cents_tens(&["($20", "and", "50"], "($20.55)", true)]
    #[case::scale_with_written_tens(&["200", "thousand", "50"], "200,055", true)]
    #[case::point_to_dollars(&["2", "point"], "$2.50", true)]
    #[case::decimal_to_percent(&["2", "point", "5"], "2.55%", true)]
    #[case::century_to_year(&["twenty"], "2024", true)]
    #[case::scale_no_second_scale(&["200", "thousand"], "200,000,000,000", false)]
    #[case::decimal_scale_step(&["1.2", "million"], "2,199,999", false)]
    #[case::spoken_compound_not_decimal_dollars(&["twenty", "four"], "$2.40", false)]
    #[case::spoken_compound_not_decimal(&["twenty", "four"], "2.4", false)]
    fn is_number_prefix_matches_exact_spoken_continuations(
        #[case] tail: &[&str],
        #[case] joined: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(is_number_prefix(tail, joined), expected);
    }
}
