//! The spoken forms a recognizer may write for a term holding a digit:
//! "d b two" for `db2`.

use std::collections::HashSet;

use super::super::number_words::{is_up_to_twenty, word_for};
use super::super::symbol_words;

const MAX_VARIANTS: usize = 8;
/// A term with more parts than this is a serial number, not a word, and
/// its spoken forms would number in the millions.
const MAX_SEGMENTS: usize = 8;

/// A variant made only of these, digits, or number words would rewrite
/// ordinary speech ("no1" as "no one"). Small on purpose: only words that
/// plausibly sit next to a digit in a term.
const COMMON_TOKENS: &[&str] = &[
    "a",
    "an",
    "i",
    "in",
    "on",
    "at",
    "to",
    "do",
    "no",
    "go",
    "is",
    "it",
    "of",
    "or",
    "as",
    "by",
    "if",
    "be",
    "we",
    "he",
    "me",
    "my",
    "so",
    "up",
    "any",
    "all",
    "for",
    "the",
    "and",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "zero",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
    "twenty",
];

/// How a recognizer renders a compact term: digits as words, a hyphen as
/// a break, a short letter run spelled out, a symbol by its name. Only a
/// term with letters and digits expands. Numbers belong to the number
/// parser, which needs to see the unit after "two point five".
fn expand_term_variants(term: &str) -> Vec<String> {
    if !can_expand(term) {
        return Vec::new();
    }
    let Some(segments) = segments(term) else {
        return Vec::new();
    };
    let mut names_symbol = false;
    let mut options: Vec<Vec<String>> = segments
        .iter()
        .enumerate()
        .filter_map(|(at, segment)| {
            if is_digits(segment) {
                let mut choices = vec![spelled_digits(segment), segment.clone()];
                if let Some(word) = one_word(segment) {
                    choices.push(word.to_owned());
                }
                Some(choices)
            } else if segment == "-" || segment == "_" {
                None
            } else if let Some((symbol, spoken)) = named_symbol(segment) {
                names_symbol = true;
                let mut choices = vec![spoken.to_owned()];
                choices.extend(
                    symbol_words::listed_names(symbol)
                        .into_iter()
                        .filter(|&name| name != spoken)
                        .map(str::to_owned),
                );
                if let Some(point) = symbol_words::decimal_point_name(&segments, at) {
                    choices.push(point.to_owned());
                }
                Some(choices)
            } else {
                let mut choices = vec![segment.clone()];
                if (2..=3).contains(&segment.len()) {
                    choices.push(spaced(segment));
                }
                Some(choices)
            }
        })
        .collect();
    // The likeliest rendering first, so the cap never drops it.
    let mut ordered = Vec::new();
    let mut offer = |variant: &str| {
        if !variant.eq_ignore_ascii_case(term)
            && !ordered.iter().any(|other| other == variant)
            && !variant.split_whitespace().all(|token| {
                let token = token.to_ascii_lowercase();
                COMMON_TOKENS.contains(&token.as_str())
                    || is_up_to_twenty(&token)
                    || token.chars().all(char::is_numeric)
            })
        {
            ordered.push(variant.to_owned());
        }
        ordered.len() == MAX_VARIANTS
    };
    let dehyphenated = collapse(&term.replace(['-', '_'], " "));
    offer(&dehyphenated);
    // A recognizer that writes a symbol's name writes the digits as words too.
    if names_symbol {
        let spoken: Vec<_> = options.iter().map(|choices| choices[0].as_str()).collect();
        offer(&spoken.join(" "));
    }
    for choices in &mut options {
        choices.sort_unstable();
    }
    visit_spellings(&options, &mut String::new(), &mut offer);
    ordered
}

pub(super) fn can_expand(term: &str) -> bool {
    term.bytes().any(|b| b.is_ascii_digit()) && term.bytes().any(|b| b.is_ascii_alphabetic())
}

/// `[A-Za-z]+`, `[0-9]+`, and each symbol a spoken name types, `-` and `_`
/// among them. `None` when the term holds a character no name says.
fn segments(term: &str) -> Option<Vec<String>> {
    let mut segments: Vec<String> = Vec::new();
    let mut previous: Option<char> = None;
    for c in term.chars() {
        if c.is_whitespace() {
            previous = None;
            continue;
        }
        if c.is_ascii_alphanumeric() {
            match (previous, segments.last_mut()) {
                (Some(last), Some(segment))
                    if last.is_ascii_alphanumeric()
                        && last.is_ascii_digit() == c.is_ascii_digit() =>
                {
                    segment.push(c);
                }
                _ => segments.push(c.to_string()),
            }
        } else if symbol_words::is_symbol(c) {
            segments.push(c.to_string());
        } else {
            return None;
        }
        if segments.len() > MAX_SEGMENTS {
            return None;
        }
        previous = Some(c);
    }
    Some(segments)
}

fn named_symbol(segment: &str) -> Option<(char, &'static str)> {
    let symbol = segment
        .chars()
        .next()
        .filter(|c| !c.is_ascii_alphanumeric())?;
    Some((symbol, symbol_words::word(symbol)?))
}

fn is_digits(segment: &str) -> bool {
    !segment.is_empty() && segment.chars().all(|c| c.is_ascii_digit())
}

/// The one word a recognizer may write for "10" through "20".
fn one_word(segment: &str) -> Option<&'static str> {
    match (segment.len(), segment.parse::<usize>().ok()?) {
        (2, number @ 10..=20) => word_for(number),
        _ => None,
    }
}

fn spelled_digits(segment: &str) -> String {
    segment
        .chars()
        .filter_map(|c| word_for(c.to_digit(10)? as usize))
        .collect::<Vec<_>>()
        .join(" ")
}

fn spaced(segment: &str) -> String {
    segment
        .chars()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn visit_spellings(
    options: &[Vec<String>],
    prefix: &mut String,
    full: &mut impl FnMut(&str) -> bool,
) -> bool {
    let Some((choices, rest)) = options.split_first() else {
        return full(prefix);
    };
    let start = prefix.len();
    for choice in choices {
        if start > 0 {
            prefix.push(' ');
        }
        prefix.push_str(choice);
        if visit_spellings(rest, prefix, full) {
            return true;
        }
        prefix.truncate(start);
    }
    false
}

/// Every term's variants as `(spoken form, written form)`. A variant says
/// only the term's words, so it types them without the symbols around
/// them: "five release" types `5 release`, not `.5 release`. A form that
/// is itself a listed term is dropped: the user's own words are never
/// rewritten.
pub(super) fn variant_pairs(terms: &[String]) -> impl Iterator<Item = (String, String)> + '_ {
    variant_groups(terms).flat_map(|(term, variants)| {
        variants
            .into_iter()
            .map(move |variant| (variant, term.to_owned()))
    })
}

pub(super) fn variant_groups(terms: &[String]) -> impl Iterator<Item = (&str, Vec<String>)> {
    let listed: HashSet<String> = terms.iter().map(|term| term.to_lowercase()).collect();
    terms
        .iter()
        .filter(|term| can_expand(term))
        .map(move |term| {
            let words = term.trim_matches(|c: char| !c.is_alphanumeric());
            let mut variants = expand_term_variants(words);
            variants.retain(|variant| !listed.contains(&variant.to_ascii_lowercase()));
            (words, variants)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
            .collect()
    }

    /// Values from Python's difflib, which the thresholds were tuned on.
    #[test]
    fn variants_match_the_python_generator() {
        let cases: [(&str, &[&str]); 7] = [
            ("db2", &["d b 2", "d b two", "db 2", "db two"]),
            (
                "db2-replica",
                &[
                    "db2 replica",
                    "d b 2 replica",
                    "d b two replica",
                    "db 2 replica",
                    "db two replica",
                ],
            ),
            ("no1", &["n o 1", "n o one"]),
            ("to-do", &[]),
            ("a1", &[]),
            ("k8s", &["k 8 s", "k eight s"]),
            ("x12", &["x 12", "x one two", "x twelve"]),
        ];
        for (term, expected) in cases {
            assert_eq!(expand_term_variants(term), strings(expected), "{term}");
        }
    }

    #[test]
    fn the_cap_keeps_the_likeliest_renderings() {
        let variants = expand_term_variants("gpt4-turbo-max");
        assert_eq!(variants.len(), MAX_VARIANTS);
        assert_eq!(variants[0], "gpt4 turbo max");
        assert_eq!(
            expand_term_variants("db12.15")[0],
            "db one two dot one five"
        );
    }

    #[test]
    fn a_unicode_digit_never_panics() {
        assert!(expand_term_variants("x٣").is_empty());
        assert!(expand_term_variants("x-٣").is_empty());
    }

    #[test]
    fn a_symbol_inside_a_term_is_said_by_its_name() {
        assert_eq!(
            expand_term_variants("v1.5"),
            strings(&[
                "v one dot five",
                "v 1 dot 5",
                "v 1 dot five",
                "v 1 point 5",
                "v 1 point five",
                "v one dot 5",
                "v one point 5",
                "v one point five",
            ])
        );
        assert_eq!(expand_term_variants("v1.2.3")[0], "v one dot two dot three");
        assert!(expand_term_variants("c++20").is_empty());
    }

    #[test]
    fn a_variant_that_is_another_term_is_dropped() {
        assert_eq!(
            variant_pairs(&strings(&["db2", "db two"])).collect::<Vec<_>>(),
            pairs(&[("d b 2", "db2"), ("d b two", "db2"), ("db 2", "db2")])
        );
    }

    #[test]
    fn a_serial_number_gets_no_spoken_forms() {
        assert!(expand_term_variants("a1-b2-c3-d4-e5-f6-g7-h8-i9-j0").is_empty());
        assert_eq!(expand_term_variants("k8s").len(), 2);
    }
}
