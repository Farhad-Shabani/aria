//! What a written word still says after words already typed.

use super::numbers::{SpokenWords, WrittenNumber};
use super::spoken_parts::{CLOSE_MARKS, OPEN_MARKS, SpokenParts};

/// Written between digits and letters without being said.
const SEPARATORS: [char; 3] = ['-', ',', '$'];

#[derive(Clone, Copy, Debug)]
pub(in crate::transcription) struct Remainder<'a> {
    pub(in crate::transcription) text: &'a str,
    /// It goes on inside a number or a word, so the typed part alone may say
    /// something else, as "1" does before `,000`.
    pub(in crate::transcription) splits_run: bool,
}

/// What `word` still says after `typed`: `-1` of `NURS-1` after "NURS", and
/// nothing of `T-24B` after "T dash two four B".
///
/// `None` when it doesn't open with them.
pub(in crate::transcription) fn remainder_after<'a>(
    word: &'a str,
    typed: &[&str],
) -> Option<Remainder<'a>> {
    let word = word.trim_start_matches(OPEN_MARKS);
    let (said, rest) = word.split_at(said_through(word, typed)?);
    let after_digit = said.ends_with(|c: char| c.is_ascii_digit());
    let core = rest.trim_end_matches(|c| c == '.' || CLOSE_MARKS.contains(&c));
    // "1960s" isn't 1960, nor is `A52s` an "A fifty two".
    if after_digit && core == "s" {
        return None;
    }
    if core.is_empty() || after_digit && is_number_ending(core) {
        return Some(Remainder {
            text: "",
            splits_run: false,
        });
    }
    let goes_on_in_digits = rest
        .trim_start_matches(',')
        .starts_with(|c: char| c.is_ascii_digit());
    let spells_on = said.ends_with(char::is_alphabetic) && rest.starts_with(char::is_alphabetic);
    Some(Remainder {
        text: rest.trim_start_matches(','),
        splits_run: after_digit && goes_on_in_digits || spells_on,
    })
}

/// Where `typed` ends inside `word`: a number as it is spoken, anything else
/// letter by letter and digit by digit.
fn said_through(word: &str, typed: &[&str]) -> Option<usize> {
    // "A hundred" is one hundred, but "a" alone isn't 1.
    let spoken = SpokenWords::from_words(typed.iter().enumerate().map(|(at, &text)| {
        let is_article = text.eq_ignore_ascii_case("a") && at + 1 < typed.len();
        if is_article { "one" } else { text }
    }));
    let (mut end, mut at) = (0, 0);
    while at < typed.len() {
        if let Some((count, through)) = number_said(word, end, &spoken, at) {
            (at, end) = (at + count, through);
        } else {
            end = letters_said(word, end, typed[at])?;
            at += 1;
        }
    }
    (end > 0).then_some(end)
}

/// How many of `spoken` from `at` say the number `word` goes on with after
/// `from`, and where that number ends.
fn number_said(
    word: &str,
    from: usize,
    spoken: &SpokenWords<'_>,
    at: usize,
) -> Option<(usize, usize)> {
    let start = match from {
        // A mark that opens a number is part of its value.
        0 => 0,
        _ => word.len() - word[from..].trim_start_matches(SEPARATORS).len(),
    };
    let number = &word[start..];
    let length = number
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, ',' | '$')))
        .unwrap_or(number.len());
    let count = WrittenNumber::parse(&number[..length])?.said_in(spoken, at)?;
    Some((count, start + length))
}

/// Where `typed` ends when `word` goes on with it after `from`.
fn letters_said(word: &str, from: usize, typed: &str) -> Option<usize> {
    let mut written = word[from..].char_indices();
    let mut end = from;
    let parts = SpokenParts::of(typed);
    let mut parts = parts.texts().peekable();
    parts.peek()?;
    while let Some(part) = parts.next() {
        let after_digit = word[..end].ends_with(|c: char| c.is_ascii_digit());
        let is_unwritten = !word[end..]
            .trim_start_matches(SEPARATORS)
            .get(..part.len())
            .is_some_and(|next| next.eq_ignore_ascii_case(part));
        if after_digit && parts.peek().is_none() && is_number_ending(part) && is_unwritten {
            break;
        }
        for said in part.chars().filter(|said| !matches!(said, ',' | '$')) {
            // `QF-` and then "dash" say one dash between them.
            let is_repeated = said == '-' && word[..end].ends_with('-');
            if is_repeated && !word[end..].starts_with('-') {
                continue;
            }
            loop {
                let (at, character) = written.next()?;
                if character.to_lowercase().eq([said]) {
                    end = from + at + character.len_utf8();
                    break;
                }
                // A mark that opens a number is part of its value.
                let goes_unsaid = if SEPARATORS.contains(&character) {
                    !word[..end].ends_with(SEPARATORS)
                        && (said.is_alphabetic() || said.is_ascii_digit() && end > 0)
                } else {
                    said.is_alphabetic() && character == '.'
                };
                if !goes_unsaid {
                    return None;
                }
            }
        }
    }
    Some(end)
}

/// The letters written after a number without changing which one it is.
fn is_number_ending(text: &str) -> bool {
    matches!(text, "st" | "nd" | "rd" | "th" | "s")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::code("NURS-1", &["NURS"], Some("-1"))]
    #[case::longer_code("CHG-INC-4410", &["CHG", "dash", "INC"], Some("-4410"))]
    #[case::file_name("bench.example.com", &["bench"], Some(".example.com"))]
    #[case::digits_grouped_otherwise("773-5550144.", &["7735"], Some("550144."))]
    #[case::number_then_symbol("26%", &["twenty", "six"], Some("%"))]
    #[case::spelled_letters("V-E-D-A", &["V", "E"], Some("-D-A"))]
    #[case::said_whole("T-24B", &["T", "dash", "two", "four", "B"], Some(""))]
    #[case::same_number("160", &["one", "hundred", "and", "sixty"], Some(""))]
    #[case::same_number_after_an_article("160", &["a", "hundred", "and", "sixty"], Some(""))]
    #[case::number_inside_a_code("U52", &["U", "fifty", "two"], Some(""))]
    #[case::number_opening_a_code("27P1", &["twenty", "seven", "P", "one"], Some(""))]
    #[case::rest_after_a_said_number("B-52-9", &["B", "fifty", "two"], Some("-9"))]
    #[case::plural_in_a_code("A52s", &["A", "fifty", "two"], None)]
    #[case::unit_after_a_number("30s", &["thirty"], None)]
    #[case::capital_ending_already_typed("K8S-cluster", &["K8S"], Some("-cluster"))]
    #[case::ending_set_apart("K8-S-cluster", &["K8S"], Some("-cluster"))]
    #[case::plural_already_typed("k8s-cluster", &["k8s"], Some("-cluster"))]
    #[case::same_day("23", &["23rd"], Some(""))]
    #[case::same_initials("p.m.", &["PM"], Some(""))]
    #[case::other_number("203.0.113.34", &["2.0"], None)]
    #[case::other_amount("$24,439.17", &["24,490"], None)]
    #[case::inside_a_said_number("0426-902", &["zero", "four", "two", "six", "dash", "nine"], Some("02"))]
    #[case::dash_typed_twice("SKU-4QF-7712", &["SKU", "dash", "4", "QF-", "dash"], Some("7712"))]
    #[case::name_begun_as_a_word("patientmail.example.com", &["patient"], Some("mail.example.com"))]
    #[case::other_word("POL-77", &["P", "or"], None)]
    #[case::option("--dry-run", &["dry"], Some("-run"))]
    #[case::second_dash("--help", &["dash"], Some("-help"))]
    #[case::second_symbol("C++", &["C", "plus"], Some("+"))]
    #[case::minus_never_typed("-4.5", &["4"], None)]
    #[case::nothing_typed("NURS-1", &[], None)]
    fn the_rest_of_a_word_follows_what_was_typed(
        #[case] word: &str,
        #[case] typed: &[&str],
        #[case] rest: Option<&str>,
    ) {
        let remainder = remainder_after(word, typed);
        assert_eq!(remainder.map(|remainder| remainder.text), rest);
    }

    #[rstest::rstest]
    #[case::digits("1000", "1", true)]
    #[case::grouped_digits("1,000", "1", true)]
    #[case::letters("RINA", "R", true)]
    #[case::part_of_a_code("NURS-1", "NURS", false)]
    #[case::unit("10x", "10", false)]
    fn a_rest_inside_a_run_is_told_apart(
        #[case] word: &str,
        #[case] typed: &str,
        #[case] splits_run: bool,
    ) {
        assert_eq!(
            remainder_after(word, &[typed]).unwrap().splits_run,
            splits_run
        );
    }
}
