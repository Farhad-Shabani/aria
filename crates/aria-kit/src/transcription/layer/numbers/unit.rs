use super::grammar::Number;

// Units a digit counts in technical text, where "5 gigabytes" reads
// better than "five gigabytes". Seconds, minutes and hours are left out:
// "give me two seconds" is plain talk. So are bits: "not one bit".
const TECHNICAL_UNITS: [&str; 30] = [
    "byte",
    "bytes",
    "gigabit",
    "gigabits",
    "gigabyte",
    "gigabytes",
    "gigahertz",
    "hertz",
    "kilobit",
    "kilobits",
    "kilobyte",
    "kilobytes",
    "kilohertz",
    "megabit",
    "megabits",
    "megabyte",
    "megabytes",
    "megahertz",
    "microsecond",
    "microseconds",
    "millisecond",
    "milliseconds",
    "nanosecond",
    "nanoseconds",
    "petabyte",
    "petabytes",
    "pixel",
    "pixels",
    "terabyte",
    "terabytes",
];

// A technical unit as written in short, in its own case: "Ms" is no
// millisecond. A microsecond is written with the Greek mu or the micro
// sign, which look alike.
const SHORT_UNITS: [&str; 19] = [
    "GB", "GHz", "Gbps", "Hz", "KB", "MB", "MHz", "Mbps", "PB", "TB", "fps", "kB", "kHz", "kbps",
    "ms", "ns", "px", "μs", "µs",
];

/// `heard` is in its own case, alone or as a rate: `GB`, `MB/s`.
pub(super) fn is_short_for_a_unit(heard: &str) -> bool {
    let unit = heard.split_once('/').map_or(heard, |(unit, _)| unit);
    SHORT_UNITS.contains(&unit)
}

/// `word` is in small letters.
pub(super) fn is_technical_unit(word: &str) -> bool {
    TECHNICAL_UNITS.binary_search(&word).is_ok()
}

pub(super) fn is_sign(sign: char) -> bool {
    matches!(sign, '%' | '‰' | '°' | '′' | '″' | '¢' | '€' | '£' | '¥')
}

/// `word` is in small letters.
pub(super) fn names_a_unit(word: &str) -> bool {
    Unit::named(word).is_some() || is_technical_unit(word)
}

/// Whether `word`, in small letters, is a technical unit that `number`
/// counts: "five gigabytes", "one gigabyte". "one gigabytes" counts none,
/// as "one dollars" doesn't.
pub(super) fn counts_a_technical_unit(word: &str, number: &Number) -> bool {
    is_technical_unit(word) && (!word.ends_with('s') || number.integer() != Some(1))
}

/// What a number counts, said right after it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Unit {
    Dollar,
    Cent,
    Percent,
}

impl Unit {
    /// The unit `word` names after `number`. "one dollars" names none: a
    /// count of one takes the singular.
    pub(super) fn parse(word: &str, number: &Number) -> Option<Self> {
        let unit = Self::named(word)?;
        let plural = word.ends_with('s');
        (!plural || number.integer() != Some(1)).then_some(unit)
    }

    /// The unit `word` names, whatever the count before it.
    fn named(word: &str) -> Option<Self> {
        match word {
            "dollar" | "dollars" => Some(Self::Dollar),
            "cent" | "cents" => Some(Self::Cent),
            "percent" => Some(Self::Percent),
            _ => None,
        }
    }

    /// `number` with its unit: `$5`, `$2.50`, `$2,450`, `$0.25`, `5%`. `None`
    /// for cents with a decimal or a scale word: "two million cents".
    pub(super) fn write(self, number: &Number) -> Option<String> {
        match self {
            // One decimal place of dollars reads as tens of cents.
            Self::Dollar if number.decimal_places() == Some(1) => {
                Some(dollars(&format!("{number}0")))
            }
            Self::Dollar => Some(dollars(&number.to_string())),
            Self::Cent => number.integer().map(in_dollars),
            Self::Percent => Some(format!("{number}%")),
        }
    }
}

/// "five dollars and twenty cents" as `$5.20`. `None` unless both are whole
/// counts, with under a hundred cents.
pub(super) fn dollars_and_cents(dollars: &Number, cents: &Number) -> Option<String> {
    let cents = cents.integer().filter(|cents| *cents < 100)?;
    let total = dollars.integer()?.checked_mul(100)?.checked_add(cents)?;
    Some(in_dollars(total))
}

/// `cents` as dollars: 125 is `$1.25`.
fn in_dollars(cents: u128) -> String {
    dollars(&format!("{}.{:02}", cents / 100, cents % 100))
}

/// `amount` as dollars, its whole part grouped by thousands: `2450.50` is
/// `$2,450.50`.
fn dollars(amount: &str) -> String {
    let whole = amount
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(amount.len());
    let mut written = String::from("$");
    for (at, digit) in amount[..whole].char_indices() {
        if at > 0 && (whole - at).is_multiple_of(3) {
            written.push(',');
        }
        written.push(digit);
    }
    written + &amount[whole..]
}

#[cfg(test)]
mod tests {
    use super::TECHNICAL_UNITS;

    #[test]
    fn technical_units_are_sorted() {
        assert!(TECHNICAL_UNITS.is_sorted());
    }
}
