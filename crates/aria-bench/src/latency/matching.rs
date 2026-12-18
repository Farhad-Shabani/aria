//! Which reference groups the field's final words wrote, and which output
//! words wrote them.
//!
//! A group is the written form of one or more spoken words: `twenty five`
//! written as `25`, or `New York` as two words. Every group takes part in the
//! alignment, including words that do not count, such as another speaker's.
//! So a guest's `go` can make the owner's `go` ambiguous instead of lending it
//! a receipt.

use std::ops::Range;

use super::edits::words;
use crate::word_errors::{Pairing, equal_pairs};

/// How strictly an output word must equal its reference word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Comparison {
    /// Spelling, case and symbols match the written reference.
    Exact,
    /// Case is ignored: the weaker check for references without a written form.
    CaseFolded,
}

impl Comparison {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::CaseFolded => "case-folded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    /// Every word of the group matched, on these adjacent output words.
    Landed(Range<usize>),
    Missed,
    /// Another equally cheap alignment pairs these words differently, so the
    /// output cannot say which spoken word it wrote.
    Ambiguous,
}

/// The outcome of each group in `groups`, given each group's written form.
pub(super) fn match_groups(
    groups: &[&str],
    output: &[&str],
    comparison: Comparison,
) -> Vec<Outcome> {
    let key = |word: &str| match comparison {
        Comparison::Exact => word.to_owned(),
        Comparison::CaseFolded => word.to_lowercase(),
    };
    let mut reference = Vec::new();
    let spans: Vec<Range<usize>> = groups
        .iter()
        .map(|form| {
            let start = reference.len();
            reference.extend(words(form).iter().map(|word| key(word)));
            start..reference.len()
        })
        .collect();
    let output: Vec<String> = output.iter().map(|word| key(word)).collect();

    let pairs = equal_pairs(reference.len(), output.len(), |row, column| {
        if reference[row] == output[column] {
            Pairing::Equal
        } else {
            Pairing::Unequal
        }
    });
    let mut partner = vec![None; reference.len()];
    for &(row, column) in &pairs.preferred {
        partner[row] = Some(column);
    }
    let mut row_alternatives = vec![0_usize; reference.len()];
    let mut column_alternatives = vec![0_usize; output.len()];
    for &(row, column) in &pairs.optimal {
        row_alternatives[row] += 1;
        column_alternatives[column] += 1;
    }

    spans
        .into_iter()
        .map(|span| {
            let ambiguous = span.clone().any(|row| match partner[row] {
                Some(column) => row_alternatives[row] > 1 || column_alternatives[column] > 1,
                None => row_alternatives[row] > 0,
            });
            if ambiguous {
                return Outcome::Ambiguous;
            }
            let Some(columns) = span.map(|row| partner[row]).collect::<Option<Vec<_>>>() else {
                return Outcome::Missed;
            };
            match columns.first() {
                Some(&first) if columns.iter().copied().eq(first..first + columns.len()) => {
                    Outcome::Landed(first..first + columns.len())
                }
                _ => Outcome::Missed,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcomes(groups: &[&str], output: &str, comparison: Comparison) -> Vec<Outcome> {
        let output = words(output);
        let output: Vec<&str> = output.iter().map(String::as_str).collect();
        match_groups(groups, &output, comparison)
    }

    #[test]
    fn a_repeated_word_written_once_lands_neither_occurrence() {
        assert_eq!(
            outcomes(&["go", "go"], "go", Comparison::Exact),
            [Outcome::Ambiguous, Outcome::Ambiguous]
        );
        assert_eq!(
            outcomes(&["go", "go"], "go go", Comparison::Exact),
            [Outcome::Landed(0..1), Outcome::Landed(1..2)]
        );
    }

    #[test]
    fn a_group_lands_whole_on_adjacent_words() {
        assert_eq!(
            outcomes(&["25", "New York"], "25 New York.", Comparison::Exact),
            [Outcome::Landed(0..1), Outcome::Landed(1..3)]
        );
        assert_eq!(
            outcomes(&["New York"], "New big York", Comparison::Exact),
            [Outcome::Missed]
        );
        assert_eq!(
            outcomes(&["twenty", "five"], "25", Comparison::Exact),
            [Outcome::Missed, Outcome::Missed]
        );
    }

    #[test]
    fn a_substitution_or_wrong_case_is_a_miss_unless_case_is_folded() {
        assert_eq!(
            outcomes(&["the", "cat"], "The bat", Comparison::Exact),
            [Outcome::Missed, Outcome::Missed]
        );
        assert_eq!(
            outcomes(&["the", "cat"], "The bat", Comparison::CaseFolded),
            [Outcome::Landed(0..1), Outcome::Missed]
        );
    }
}
