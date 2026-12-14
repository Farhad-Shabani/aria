//! The spoken forms a recognizer may write for a term holding a digit:
//! "d b two" for `db2`.

use std::collections::{BTreeSet, HashSet};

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
    if !term.bytes().any(|b| b.is_ascii_alphabetic()) || !term.bytes().any(|b| b.is_ascii_digit()) {
        return Vec::new();
    }
    let Some(segments) = segments(term) else {
        return Vec::new();
    };
    if segments.len() > MAX_SEGMENTS {
        return Vec::new();
    }
    let between_digits = |at: usize| {
        at > 0
            && is_digits(&segments[at - 1])
            && segments.get(at + 1).is_some_and(|next| is_digits(next))
    };
    let mut names_symbol = false;
    let options: Vec<Renderings> = segments
        .iter()
        .enumerate()
        .map(|(at, segment)| {
            if is_digits(segment) {
                let mut alternatives = vec![segment.clone()];
                if let Some(word) = one_word(segment) {
                    alternatives.push(word.to_owned());
                }
                Renderings {
                    spoken: spelled_digits(segment),
                    alternatives,
                }
            } else if segment == "-" || segment == "_" {
                Renderings::default()
            } else if let Some((symbol, spoken)) = named_symbol(segment) {
                names_symbol = true;
                let mut alternatives: Vec<String> = symbol_words::listed_names(symbol)
                    .into_iter()
                    .filter(|&name| name != spoken)
                    .map(str::to_owned)
                    .collect();
                if symbol == '.' && between_digits(at) {
                    alternatives.push("point".to_owned());
                }
                Renderings {
                    spoken: spoken.to_owned(),
                    alternatives,
                }
            } else {
                Renderings {
                    spoken: segment.clone(),
                    alternatives: (2..=3)
                        .contains(&segment.len())
                        .then(|| spaced(segment))
                        .into_iter()
                        .collect(),
                }
            }
        })
        .collect();
    let ok = |variant: &str| {
        !variant.is_empty()
            && !variant.eq_ignore_ascii_case(term)
            && !variant.split_whitespace().all(|token| {
                let token = token.to_lowercase();
                COMMON_TOKENS.contains(&token.as_str())
                    || is_up_to_twenty(&token)
                    || token.chars().all(char::is_numeric)
            })
    };

    // The likeliest rendering first, so the cap never drops it.
    let mut ordered = Vec::new();
    let dehyphenated = collapse(&term.replace(['-', '_'], " "));
    if ok(&dehyphenated) {
        ordered.push(dehyphenated);
    }
    // A recognizer that writes a symbol's name writes the digits as words too.
    if names_symbol {
        let spoken: Vec<&str> = options
            .iter()
            .map(|option| option.spoken.as_str())
            .collect();
        let spoken = collapse(&spoken.join(" "));
        if ok(&spoken) && !ordered.contains(&spoken) {
            ordered.push(spoken);
        }
    }
    let mut rest = BTreeSet::new();
    for combination in product(&options) {
        let variant = collapse(&combination.join(" "));
        if ok(&variant) && !ordered.contains(&variant) {
            rest.insert(variant);
        }
    }
    ordered.extend(rest);
    ordered.truncate(MAX_VARIANTS);
    ordered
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

#[derive(Default)]
struct Renderings {
    spoken: String,
    alternatives: Vec<String>,
}

fn product(options: &[Renderings]) -> Vec<Vec<&str>> {
    options
        .iter()
        .fold(vec![Vec::new()], |combinations, choices| {
            combinations
                .iter()
                .flat_map(|combination| {
                    std::iter::once(&choices.spoken)
                        .chain(&choices.alternatives)
                        .map(move |choice| {
                            let mut next = combination.clone();
                            next.push(choice.as_str());
                            next
                        })
                })
                .collect()
        })
}

/// Every term's variants as `(spoken form, written form)`. A variant says
/// only the term's words, so it types them without the symbols around
/// them: "five release" types `5 release`, not `.5 release`. A form that
/// is itself a listed term is dropped: the user's own words are never
/// rewritten.
pub(super) fn variant_pairs(terms: &[String]) -> impl Iterator<Item = (String, String)> + '_ {
    let listed: HashSet<String> = terms.iter().map(|term| term.to_lowercase()).collect();
    terms
        .iter()
        .flat_map(|term| {
            let words = term.trim_matches(|c: char| !c.is_alphanumeric());
            expand_term_variants(words)
                .into_iter()
                .map(move |variant| (variant, words.to_owned()))
        })
        .filter(move |(variant, _)| !listed.contains(&variant.to_lowercase()))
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
