//! When each spoken word landed in its output, and how two builds compare.
//!
//! A trial's output reports every edit on the shared clock, and the text it
//! ends with. Each reference group, the written form of one or more spoken
//! words, gets a receipt: the time its words last became intact, or why it
//! has none.

pub mod align;
mod alignment;
mod block;
pub mod compare;
mod edits;
mod matching;
mod pasteboard;
mod record;
mod report;
pub mod run;
pub mod schedule;
mod score;
mod stages;
pub mod stats;
pub mod target;
pub mod textgrid;

use std::ops::Range;

use aria_bench_driver::OutputEdit;

use alignment::Alignment;
pub use alignment::{AlignmentError, InvalidAlignment, SAMPLE_NANOS};
pub use block::BlockEnd;
pub use edits::EditError;
pub use matching::Comparison;
use matching::Outcome;
pub use score::{Phases, TrialScore};
pub use stages::{Attribution, Spread, Stage, StageReport, Stages, Trace};

/// What became of one reference group in a trial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Receipt {
    /// When the last of its written words landed, on the output's clock.
    Landed(u64),
    Missed,
    /// The output wrote it, but cannot say which spoken word it wrote.
    Ambiguous,
}

/// A group's receipt, and where the words that wrote it sit in the final
/// text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Received {
    receipt: Receipt,
    /// Byte ranges of its written words in the final text. Empty unless it
    /// landed.
    words: Vec<Range<usize>>,
}

/// What became of each group, given its written form, from the edits an
/// output reported and its final text.
fn receipts(
    edits: &[OutputEdit],
    final_text: &str,
    groups: &[&str],
    comparison: Comparison,
) -> Result<Vec<Received>, EditError> {
    let tokens = edits::landed_tokens(edits, final_text)?;
    let output: Vec<&str> = tokens
        .iter()
        .map(|token| &final_text[token.range.clone()])
        .collect();
    let unreceived = |receipt| Received {
        receipt,
        words: Vec::new(),
    };
    Ok(matching::match_groups(groups, &output, comparison)
        .into_iter()
        .map(|outcome| match outcome {
            Outcome::Landed(words) => {
                let words = &tokens[words];
                Received {
                    receipt: Receipt::Landed(
                        words
                            .iter()
                            .map(|token| token.landed_ns)
                            .max()
                            .expect("a landed group has words"),
                    ),
                    words: words.iter().map(|token| token.range.clone()).collect(),
                }
            }
            Outcome::Missed => unreceived(Receipt::Missed),
            Outcome::Ambiguous => unreceived(Receipt::Ambiguous),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(at_ns: u64, replaced: Range<usize>, inserted: &str) -> OutputEdit {
        OutputEdit {
            at_ns,
            replaced,
            inserted: inserted.to_owned(),
        }
    }

    fn receipts_only(edits: &[OutputEdit], final_text: &str, groups: &[&str]) -> Vec<Receipt> {
        receipts(edits, final_text, groups, Comparison::Exact)
            .unwrap()
            .into_iter()
            .map(|received| received.receipt)
            .collect()
    }

    #[test]
    fn a_group_lands_with_its_last_word_and_ignores_its_period() {
        let edits = [
            edit(450, 0..0, "25"),
            edit(500, 2..2, " New"),
            edit(560, 6..6, " York"),
            edit(640, 11..11, "."),
        ];
        let received = receipts(
            &edits,
            "25 New York.",
            &["25", "New York"],
            Comparison::Exact,
        )
        .unwrap();
        assert_eq!(
            received
                .iter()
                .map(|group| (group.receipt, group.words.as_slice()))
                .collect::<Vec<_>>(),
            [
                (Receipt::Landed(450), std::slice::from_ref(&(0..2))),
                (Receipt::Landed(560), &[3..6, 7..11][..]),
            ]
        );
    }

    #[test]
    fn a_corrected_word_lands_at_its_correction() {
        let edits = [edit(10, 0..0, "cat"), edit(30, 0..1, "b")];
        assert_eq!(
            receipts_only(&edits, "bat", &["bat"]),
            [Receipt::Landed(30)]
        );
        assert_eq!(
            receipts_only(&edits[..1], "cat", &["bat"]),
            [Receipt::Missed]
        );
    }
}
