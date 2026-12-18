//! Word-level alignment of a hypothesis against its reference.
//!
//! Word error rate is the sum of substitutions, deletions, and insertions over
//! the reference length. Reporting the three separately says *how* a backend
//! failed: a model that hallucinates and a model that goes quiet can share a
//! rate while behaving nothing alike.

use std::collections::HashMap;
use std::ops::Range;

/// Alignment weights taken from NIST `sclite`.
///
/// They never enter the reported counts: the alignment minimizes the number of
/// edits first. Several alignments can share that minimum while splitting the
/// edits differently, and these weights decide which of those wins, so the
/// split follows a stated policy instead of whichever path a tie-break
/// happened to reach.
const SUBSTITUTION_WEIGHT: u32 = 4;
const DELETION_WEIGHT: u32 = 3;
const INSERTION_WEIGHT: u32 = 3;

/// How a hypothesis differs from its reference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Alignment {
    pub substitutions: usize,
    pub deletions: usize,
    pub insertions: usize,
}

/// Aligns two word sequences, both already normalized.
pub(crate) fn align(reference: &[String], hypothesis: &[String]) -> Alignment {
    Table::words(reference, hypothesis, false).trace()
}

/// A compound can match two adjacent words at no cost.
pub(crate) fn align_compounds(reference: &[String], hypothesis: &[String]) -> Alignment {
    Table::words(reference, hypothesis, true).trace()
}

fn concatenates(first: &str, second: &str, whole: &str) -> bool {
    first.len() + second.len() == whole.len() && whole.starts_with(first) && whole.ends_with(second)
}

pub(crate) fn word_errors(reference: &str, hypothesis: &str) -> Alignment {
    align(
        &super::normalize::words(reference),
        &super::normalize::words(hypothesis),
    )
}

pub(crate) struct ExactAlignment {
    reference: Vec<Option<usize>>,
    hypothesis: Vec<Option<usize>>,
    anchors: Vec<usize>,
    errors: HashMap<(Edit, usize, Option<String>), usize>,
}

impl ExactAlignment {
    pub(crate) fn reference_span_matches(&self, span: Range<usize>) -> bool {
        contiguous(&self.reference[span])
    }

    pub(crate) fn hypothesis_span_matches(&self, span: Range<usize>) -> bool {
        contiguous(&self.hypothesis[span])
    }

    pub(crate) fn anchor(&self, position: usize) -> usize {
        self.anchors[position]
    }

    pub(crate) fn introduced_errors(&self, baseline: &Self) -> usize {
        self.errors
            .iter()
            .map(|(edit, count)| count.saturating_sub(*baseline.errors.get(edit).unwrap_or(&0)))
            .sum()
    }
}

fn contiguous(positions: &[Option<usize>]) -> bool {
    let Some(Some(first)) = positions.first() else {
        return false;
    };
    positions
        .iter()
        .enumerate()
        .all(|(offset, position)| *position == Some(first + offset))
}

pub(crate) fn exact_alignment(reference: &str, hypothesis: &str) -> ExactAlignment {
    let reference: Vec<_> = reference.split_whitespace().map(str::to_owned).collect();
    let hypothesis: Vec<_> = hypothesis.split_whitespace().map(str::to_owned).collect();
    let table = Table::words(&reference, &hypothesis, false);
    let mut alignment = ExactAlignment {
        reference: vec![None; reference.len()],
        hypothesis: vec![None; hypothesis.len()],
        anchors: vec![0; hypothesis.len()],
        errors: HashMap::new(),
    };
    for PathStep { edit, row, column } in table.path() {
        let anchor = if edit == Edit::Insertion {
            row
        } else {
            row - 1
        };
        if edit != Edit::Deletion {
            alignment.anchors[column - 1] = anchor;
        }
        if edit == Edit::Correct {
            alignment.reference[row - 1] = Some(column - 1);
            alignment.hypothesis[column - 1] = Some(row - 1);
        } else {
            let actual = (edit != Edit::Deletion).then(|| hypothesis[column - 1].clone());
            *alignment.errors.entry((edit, anchor, actual)).or_default() += 1;
        }
    }
    alignment
}

pub(crate) fn partitioned_errors(
    reference: &str,
    hypothesis: &str,
    targets: &[bool],
) -> (Alignment, Alignment) {
    let reference = super::normalize::words(reference);
    assert_eq!(reference.len(), targets.len());
    let table = Table::words(&reference, &super::normalize::words(hypothesis), false);
    let mut counts = [Alignment::default(), Alignment::default()];
    for PathStep { edit, row, .. } in table.path() {
        // Insertions belong to the following reference word, or the last word at EOF.
        let anchor = if edit == Edit::Insertion {
            row.min(reference.len().saturating_sub(1))
        } else {
            row - 1
        };
        let target = targets.get(anchor).copied().unwrap_or(false);
        counts[usize::from(target)].count(edit);
    }
    (counts[1], counts[0])
}

impl Alignment {
    pub(crate) fn count(&mut self, edit: Edit) {
        match edit {
            Edit::Correct => {}
            Edit::Substitution => self.substitutions += 1,
            Edit::Deletion => self.deletions += 1,
            Edit::Insertion => self.insertions += 1,
        }
    }
}

/// One edit on the path from the reference to the hypothesis.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Edit {
    /// The words agree.
    Correct,
    /// A reference word was heard as a different word.
    Substitution,
    /// A reference word was not heard at all.
    Deletion,
    /// A word was heard that the reference does not contain.
    Insertion,
}

/// Both indices include the tokens consumed by this edit.
#[derive(Clone, Copy)]
pub(crate) struct PathStep {
    pub(crate) edit: Edit,
    pub(crate) row: usize,
    pub(crate) column: usize,
}

pub(crate) enum Pairing {
    Equal,
    Unequal,
    Apart,
}

/// Returns edits in reverse order. The pairing callback uses zero-based indices.
pub(crate) fn cheapest_path(
    reference: usize,
    hypothesis: usize,
    pairing: impl Fn(usize, usize) -> Pairing,
) -> impl Iterator<Item = PathStep> {
    Table::fill_with(reference, hypothesis, pairing, None).path()
}

/// The equal pairs the preferred cheapest path takes, and every equal pair on
/// any cheapest path, as zero-based (reference, hypothesis) indices.
pub(crate) struct EqualPairs {
    pub(crate) preferred: Vec<(usize, usize)>,
    pub(crate) optimal: Vec<(usize, usize)>,
}

/// A pair lies on some cheapest path when the cheapest alignment of the words
/// before it plus the cheapest alignment of the words after it costs the total.
/// Edits cost the same in either direction, so the table over the reversed
/// words gives the costs after each pair.
pub(crate) fn equal_pairs(
    reference: usize,
    hypothesis: usize,
    pairing: impl Fn(usize, usize) -> Pairing,
) -> EqualPairs {
    let forward = Table::fill_with(reference, hypothesis, &pairing, None);
    let backward = Table::fill_with(
        reference,
        hypothesis,
        |row, column| pairing(reference - 1 - row, hypothesis - 1 - column),
        None,
    );
    let total = forward.cost(reference, hypothesis);
    let mut optimal = Vec::new();
    for row in 0..reference {
        for column in 0..hypothesis {
            if matches!(pairing(row, column), Pairing::Equal)
                && forward.cost(row, column)
                    + backward.cost(reference - 1 - row, hypothesis - 1 - column)
                    == total
            {
                optimal.push((row, column));
            }
        }
    }
    let mut preferred: Vec<_> = forward
        .path()
        .filter(|step| step.edit == Edit::Correct)
        .map(|step| (step.row - 1, step.column - 1))
        .collect();
    preferred.reverse();
    EqualPairs { preferred, optimal }
}

/// What a path through the table costs: its edit count, then its weight.
/// Ordering compares the count first, so the weights only break ties.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Cost {
    edits: u32,
    weight: u32,
}

impl Cost {
    fn with_edit(self, weight: u32) -> Self {
        Self {
            edits: self.edits + 1,
            weight: self.weight + weight,
        }
    }
}

impl std::ops::Add for Cost {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            edits: self.edits + other.edits,
            weight: self.weight + other.weight,
        }
    }
}

#[derive(Clone, Copy)]
enum Step {
    Single(Edit),
    JoinReference,
    JoinHypothesis,
}

impl Step {
    fn parts(self) -> (Edit, usize, usize) {
        match self {
            Self::Single(Edit::Deletion) => (Edit::Deletion, 1, 0),
            Self::Single(Edit::Insertion) => (Edit::Insertion, 0, 1),
            Self::Single(edit) => (edit, 1, 1),
            Self::JoinReference => (Edit::Correct, 2, 1),
            Self::JoinHypothesis => (Edit::Correct, 1, 2),
        }
    }
}

/// The edit-distance table, row per reference word, column per hypothesis word.
struct Table {
    reference_words: usize,
    hypothesis_words: usize,
    cells: Vec<(Cost, Step)>,
}

impl Table {
    fn words(reference: &[String], hypothesis: &[String], compounds: bool) -> Self {
        Self::fill_with(
            reference.len(),
            hypothesis.len(),
            |row, column| {
                if reference[row] == hypothesis[column] {
                    Pairing::Equal
                } else {
                    Pairing::Unequal
                }
            },
            compounds.then_some((reference, hypothesis)),
        )
    }

    fn fill_with(
        reference_words: usize,
        hypothesis_words: usize,
        pairing: impl Fn(usize, usize) -> Pairing,
        compounds: Option<(&[String], &[String])>,
    ) -> Self {
        let mut table = Self {
            reference_words,
            hypothesis_words,
            cells: vec![
                (Cost::default(), Step::Single(Edit::Correct));
                (reference_words + 1) * (hypothesis_words + 1)
            ],
        };
        table.fill_borders();

        for row in 1..=reference_words {
            for column in 1..=hypothesis_words {
                let diagonal = match pairing(row - 1, column - 1) {
                    Pairing::Equal => Some(Step::Single(Edit::Correct)),
                    Pairing::Unequal => Some(Step::Single(Edit::Substitution)),
                    Pairing::Apart => None,
                };
                let join_reference = compounds.and_then(|(r, h)| {
                    (row >= 2 && concatenates(&r[row - 2], &r[row - 1], &h[column - 1]))
                        .then_some(Step::JoinReference)
                });
                let join_hypothesis = compounds.and_then(|(r, h)| {
                    (column >= 2 && concatenates(&h[column - 2], &h[column - 1], &r[row - 1]))
                        .then_some(Step::JoinHypothesis)
                });

                // Equal costs keep the first candidate, which fixes the error split.
                let cheapest = diagonal
                    .into_iter()
                    .chain(join_reference)
                    .chain(join_hypothesis)
                    .chain([Step::Single(Edit::Deletion), Step::Single(Edit::Insertion)])
                    .map(|step| table.candidate(row, column, step))
                    .min_by_key(|&(cost, _)| cost)
                    .expect("deletion and insertion are always available");
                table.set(row, column, cheapest);
            }
        }
        table
    }

    fn candidate(&self, row: usize, column: usize, step: Step) -> (Cost, Step) {
        let (edit, up, left) = step.parts();
        let previous = self.cells[self.cell(row - up, column - left)].0;
        let cost = match edit {
            Edit::Correct => previous,
            Edit::Substitution => previous.with_edit(SUBSTITUTION_WEIGHT),
            Edit::Deletion => previous.with_edit(DELETION_WEIGHT),
            Edit::Insertion => previous.with_edit(INSERTION_WEIGHT),
        };
        (cost, step)
    }

    /// An empty hypothesis deletes every reference word; an empty reference
    /// makes every hypothesis word an insertion.
    fn fill_borders(&mut self) {
        for row in 1..=self.reference_words {
            self.set(row, 0, self.candidate(row, 0, Step::Single(Edit::Deletion)));
        }
        for column in 1..=self.hypothesis_words {
            self.set(
                0,
                column,
                self.candidate(0, column, Step::Single(Edit::Insertion)),
            );
        }
    }

    fn path(self) -> impl Iterator<Item = PathStep> {
        let mut at = (self.reference_words, self.hypothesis_words);
        std::iter::from_fn(move || {
            let (row, column) = at;
            if row == 0 && column == 0 {
                return None;
            }
            let cell = self.cell(row, column);
            let (edit, up, left) = self.cells[cell].1.parts();
            at = (row - up, column - left);
            Some(PathStep { edit, row, column })
        })
    }

    fn trace(self) -> Alignment {
        let mut alignment = Alignment::default();
        for step in self.path() {
            alignment.count(step.edit);
        }
        alignment
    }

    fn cell(&self, row: usize, column: usize) -> usize {
        row * (self.hypothesis_words + 1) + column
    }

    fn cost(&self, row: usize, column: usize) -> Cost {
        self.cells[self.cell(row, column)].0
    }

    fn set(&mut self, row: usize, column: usize, value: (Cost, Step)) {
        let cell = self.cell(row, column);
        self.cells[cell] = value;
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    /// Cases and their expected counts, produced by an independent word-error
    /// scorer over the same pairs.
    const SCORER_CASES: &str = include_str!("scorer-parity.jsonl");

    #[derive(Deserialize)]
    struct ScorerCase {
        reference: String,
        hypothesis: String,
        substitutions: usize,
        deletions: usize,
        insertions: usize,
    }

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn tied_paths_prefer_deletion_before_insertion() {
        let alignment = exact_alignment("a b", "b a");
        assert_eq!(alignment.anchor(1), 0);
    }

    #[test]
    fn compound_matches_break_ties_with_substitutions_in_both_directions() {
        let separate = words("white paper");
        let joined = words("whitepaper paper");
        assert_eq!(
            align_compounds(&separate, &joined),
            Alignment {
                insertions: 1,
                ..Default::default()
            }
        );
        assert_eq!(
            align_compounds(&joined, &separate),
            Alignment {
                deletions: 1,
                ..Default::default()
            }
        );
        assert_eq!(align(&separate, &joined).substitutions, 1);
    }

    #[test]
    fn every_case_matches_an_independent_scorer() {
        let mut differences = Vec::new();
        for case in SCORER_CASES.lines() {
            let case: ScorerCase = serde_json::from_str(case).expect("the case should parse");
            let alignment = align(&words(&case.reference), &words(&case.hypothesis));
            let expected = Alignment {
                substitutions: case.substitutions,
                deletions: case.deletions,
                insertions: case.insertions,
            };
            if alignment != expected {
                differences.push(format!(
                    "  {:?} -> {:?}\n    expected {expected:?}\n    ours     {alignment:?}",
                    case.reference, case.hypothesis
                ));
            }
        }
        assert!(
            differences.is_empty(),
            "{} of {} cases differ:\n{}",
            differences.len(),
            SCORER_CASES.lines().count(),
            differences.join("\n")
        );
    }

    #[test]
    fn exact_alignment_keeps_case_and_punctuation() {
        assert!(!exact_alignment("Cargo.toml", "cargo toml").reference_span_matches(0..1));
    }

    #[test]
    fn an_insertion_is_charged_to_the_following_reference_word() {
        let (target, background) = partitioned_errors(
            "open aria now",
            "open wrong aria now",
            &[false, true, false],
        );

        assert_eq!(target.insertions, 1);
        assert_eq!(background, Alignment::default());
    }
}
