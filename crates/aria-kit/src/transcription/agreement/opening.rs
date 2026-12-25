use std::{cell::LazyCell, ops::Range};

use super::{SpokenParts, SpokenWords, Word, WrittenNumber, said_in_pieces, spoken};

/// How a decode opens with words it was expected to say again.
pub(super) struct Opening {
    pub(super) words: usize,
    /// How many words differ between those and the expected ones.
    pub(super) revised: usize,
    /// How many expected words no decode word stands for.
    pub(super) missing: usize,
    /// Earliest decode word matched to any expected word (one-to-one or spelling).
    pub(super) first_said: Option<usize>,
    /// Each one-to-one expected word said again, with the decode word saying it.
    pub(super) pairs: Vec<(usize, usize)>,
    pub(super) last_matched_end: Option<u64>,
    /// `unlike_next[at]`: how many words differ between `next` and the
    /// opening of the decode from word `at`. Decode words past it are free.
    pub(super) unlike_next: Vec<usize>,
}

impl Opening {
    /// Lines `decode` up with `expected`, in order, so the fewest words
    /// differ. A `clipped` first word may be missing at no cost, and so may
    /// the decode words its end was heard as ([`ClippedEnd`]). A word
    /// doesn't differ from words that spell it out, as `2-step` and "two
    /// dash step", nor `1` from "one", unless timings place them apart.
    /// Decode words don't spell out the last expected word when a word of
    /// `next` needs one of them to be said again ([`said_again`]). The "I" of
    /// "plan AI, I think" is no letter of `AI`.
    ///
    /// Ties go first to the new words closest to `next`, which tell a
    /// reworded last word from a new one. Then to the fewest new words
    /// ending before `cut`, since everything before a cut was delivered. Then to paired words
    /// that share audio, give or take a word's drifting edges. Then to the
    /// fewest words taken as spelled out. Last, to more words said again,
    /// since the decode heard that audio.
    pub(super) fn of(
        expected: &[Word],
        clipped: bool,
        next: &[Word],
        decode: &[Word],
        cut: Option<u64>,
    ) -> Self {
        let line = LineUp::new(expected, decode);
        let LineUp {
            said, spellings, ..
        } = &line;
        let (rows, columns) = (expected.len(), decode.len());
        let next_spoken = spoken_texts(next);
        let after = unlike_next(next_spoken.len(), columns, |row, at| {
            next_spoken[row] != said[at]
        });
        let fragments = clipped
            .then(|| ClippedEnd::find(&line, next))
            .flatten()
            .map(|clip| clip.fragments);
        // early[at]: how many decode words from `at` on end before the cut.
        let mut early = vec![0_usize; columns + 1];
        for at in (0..columns).rev() {
            let before_cut = decode[at]
                .span
                .as_ref()
                .zip(cut)
                .is_some_and(|(span, cut)| span.end <= cut);
            early[at] = early[at + 1] + usize::from(before_cut);
        }

        // What one more step of a line-up adds: words that differ, then
        // paired words timed apart, then words taken as spelled
        // out. A speaker may spell a word out right after saying it.
        let unpaired = [1, 0, 0];
        let paired = |row: usize, column: usize| {
            let differs = !spellings.same[row][column];
            let apart = expected[row].lies_apart_from(&decode[column]);
            [
                usize::from(differs) + usize::from(differs && apart),
                usize::from(apart),
                0,
            ]
        };
        let add = |cost: [usize; 3], step: [usize; 3]| {
            [cost[0] + step[0], cost[1] + step[1], cost[2] + step[2]]
        };
        // A spelling costs no differing word, so it would outrank a waiting
        // word the decode says again.
        let through = expected
            .last()
            .and_then(|word| Some(word.span.as_ref()?.end));
        let confirmed = LazyCell::new(|| said_again(next, &next_spoken, decode, said, through));
        let costs_waiting = |run: Range<usize>| confirmed[run.start] > confirmed[run.end];
        let spellings_at = |row: usize, column: usize| {
            let costs_waiting = &costs_waiting;
            spellings.ending_at[row].iter().filter(move |s| {
                s.decode.end == column
                    && (row != rows || s.decode.len() == 1 || !costs_waiting(s.decode.clone()))
            })
        };

        // cost[row][column]: the cheapest line-up of the first `row`
        // expected words with the first `column` decode words.
        let mut cost = vec![vec![[0_usize; 3]; columns + 1]; rows + 1];
        for column in 1..=columns {
            cost[0][column] = add(cost[0][column - 1], unpaired);
        }
        for row in 1..=rows {
            for column in 0..=columns {
                let mut best = add(cost[row - 1][column], unpaired);
                if column > 0 {
                    best = best
                        .min(add(cost[row - 1][column - 1], paired(row - 1, column - 1)))
                        .min(add(cost[row][column - 1], unpaired));
                }
                if row == 1 && clipped {
                    best = best.min(cost[0][column]);
                    if fragments == Some(column) {
                        best = [0; 3];
                    }
                }
                for s in spellings_at(row, column) {
                    best = best.min(add(cost[s.expected.start][s.decode.start], s.cost()));
                }
                cost[row][column] = best;
            }
        }
        let words = (0..=columns)
            .min_by_key(|&column| {
                let [revised, apart, spellings] = cost[rows][column];
                (
                    revised,
                    after[column],
                    early[column],
                    apart,
                    spellings,
                    std::cmp::Reverse(column),
                )
            })
            .unwrap_or(0);

        let mut pairs = Vec::new();
        let mut first_said = None;
        let mut last_matched_end = None;
        let (mut row, mut column) = (rows, words);
        let mut missing = 0;
        while row > 0 {
            let here = cost[row][column];
            let at_end = row == rows;
            if column > 0 && here == add(cost[row - 1][column - 1], paired(row - 1, column - 1)) {
                row -= 1;
                column -= 1;
                if at_end && spellings.same[row][column] {
                    last_matched_end = decode[column].span.as_ref().map(|span| span.end);
                }
                pairs.push((row, column));
                first_said = Some(column);
            } else if row == 1 && clipped && (here == cost[0][column] || fragments == Some(column))
            {
                break;
            } else if let Some(s) = spellings_at(row, column)
                .find(|s| here == add(cost[s.expected.start][s.decode.start], s.cost()))
            {
                if at_end && !s.revised && s.decode.end > 0 {
                    last_matched_end = decode[s.decode.end - 1].span.as_ref().map(|span| span.end);
                }
                row = s.expected.start;
                column = s.decode.start;
                first_said = Some(column);
            } else if here == add(cost[row - 1][column], unpaired) {
                row -= 1;
                missing += 1;
            } else {
                column -= 1;
            }
        }
        pairs.reverse();
        Self {
            words,
            revised: cost[rows][words][0],
            missing,
            first_said,
            pairs,
            last_matched_end,
            unlike_next: after,
        }
    }
}

struct LineUp<'a> {
    expected: &'a [Word],
    decode: &'a [Word],
    was: Vec<String>,
    said: Vec<String>,
    spellings: Spellings,
}

impl<'a> LineUp<'a> {
    fn new(expected: &'a [Word], decode: &'a [Word]) -> Self {
        let (was, said) = (spoken_texts(expected), spoken_texts(decode));
        let spellings = Spellings::of(expected, &was, decode, &said);
        Self {
            expected,
            decode,
            was,
            said,
            spellings,
        }
    }
}

/// The opening decode words that say the end of a clipped first expected
/// word, as "E F" for the end of `PDF`, and the run after them that says
/// every later expected word again.
#[derive(Clone, Copy)]
struct ClippedEnd {
    fragments: usize,
    /// Where the run after them ends.
    end: usize,
}

impl ClippedEnd {
    /// A reading of a decode as a clipped word's end, then every later
    /// expected word said again. Its fragments lie within drift of the
    /// clipped word's audio, and every run that fits must end in one place.
    ///
    /// No reading stands when `waiting` matches the decode better before
    /// the run's end than from it. Fragments cost nothing, so they would
    /// outrank waiting words the decode confirms.
    fn find(line: &LineUp<'_>, waiting: &[Word]) -> Option<Self> {
        let (rows, columns) = (line.expected.len(), line.decode.len());
        if rows < 2 {
            return None;
        }
        let inside = line
            .decode
            .iter()
            .take_while(|said| said.span.is_some() && !line.expected[0].lies_apart_from(said))
            .count();
        let fits: Vec<Self> = (0..columns.min(inside + 1))
            .flat_map(|fragments| {
                Self::ends(line, fragments)
                    .into_iter()
                    .map(move |end| Self { fragments, end })
            })
            .collect();
        // Runs from several starts may say the same words, as "forward
        // slash" and "slash" both say `slash`. The earliest says the most.
        let &first = fits.first()?;
        let fit = fits
            .iter()
            .all(|fit| fit.end == first.end)
            .then_some(first)?;
        (!fit.costs_waiting(line, waiting)).then_some(fit)
    }

    /// The end of each run of decode words from `start` that says every
    /// expected word after the first.
    fn ends(line: &LineUp<'_>, start: usize) -> Vec<usize> {
        let (rows, columns) = (line.expected.len(), line.decode.len());
        // reach[row][column]: decode words from `start` to `column` say
        // expected words from the second to `row`.
        let mut reach = vec![vec![false; columns + 1]; rows + 1];
        reach[1][start] = true;
        for row in 1..rows {
            for column in start..columns {
                if reach[row][column] {
                    for (to_row, to_column) in Self::steps(line, row, column) {
                        reach[to_row][to_column] = true;
                    }
                }
            }
        }
        (start..=columns).filter(|&end| reach[rows][end]).collect()
    }

    /// Where a run saying expected words goes on from expected word `row`
    /// and decode word `column`: one word for one, decode words spelling
    /// it out, or one decode word saying several. Each pair must share more
    /// audio than their edges drift, and a word that is all punctuation
    /// says nothing.
    fn steps(line: &LineUp<'_>, row: usize, column: usize) -> Vec<(usize, usize)> {
        let (was, said) = (&line.expected[row], &line.decode[column]);
        let mut steps = Vec::new();
        if !line.was[row].is_empty()
            && !line.said[column].is_empty()
            && line.spellings.same[row][column]
            && was.overlaps_past_drift(said)
        {
            steps.push((row + 1, column + 1));
        }
        for s in line.spellings.ending_at[row + 1..].iter().flatten() {
            if s.expected.start == row
                && s.decode.start == column
                && !s.revised
                && s.overlaps(line.expected, line.decode, Word::overlaps_past_drift)
            {
                steps.push((s.expected.end, s.decode.end));
            }
        }
        steps
    }

    /// Whether `waiting` matches the decode better from some word before
    /// the run's end than from its end. `1` and "one" count as one word
    /// here, as they do for delivered words.
    fn costs_waiting(&self, line: &LineUp<'_>, waiting: &[Word]) -> bool {
        let spoken = spoken_texts(waiting);
        let same = Spellings::of(waiting, &spoken, line.decode, &line.said).same;
        let unlike = unlike_next(spoken.len(), line.decode.len(), |row, at| !same[row][at]);
        unlike[..self.end]
            .iter()
            .any(|&before| before < unlike[self.end])
    }
}

/// Which words of a decode say which expected words, other than one to
/// one by text.
struct Spellings {
    /// `same[row][column]`: the two words are one word written two ways,
    /// as "one" and `1`.
    same: Vec<Vec<bool>>,
    ending_at: Vec<Vec<Spelling>>,
}

impl Spellings {
    /// `was` and `said` are the spoken text of `expected` and `decode`.
    fn of(expected: &[Word], was: &[String], decode: &[Word], said: &[String]) -> Self {
        let parts_of = |words: &[Word]| -> Vec<SpokenParts> {
            words
                .iter()
                .map(|word| SpokenParts::of(&word.text))
                .collect()
        };
        let (was_parts, said_parts) = (parts_of(expected), parts_of(decode));
        let was_written = WrittenNumber::parse_all(expected.iter().map(|word| word.text.as_str()));
        let said_written = WrittenNumber::parse_all(decode.iter().map(|word| word.text.as_str()));
        let said_spoken = was_written.as_ref().map(|_| {
            SpokenWords::from_words_with_written(
                decode.iter().map(|word| word.text.as_str()),
                said_written.as_deref(),
            )
        });
        let was_spoken = said_written.as_ref().map(|_| {
            SpokenWords::from_words_with_written(
                expected.iter().map(|word| word.text.as_str()),
                was_written.as_deref(),
            )
        });
        let (rows, columns) = (expected.len(), decode.len());
        let mut same = vec![vec![false; columns]; rows];
        let mut ending_at = vec![Vec::new(); rows + 1];
        for row in 0..rows {
            let was_num = was_written
                .as_ref()
                .and_then(|written| written[row].as_ref());
            for column in 0..columns {
                let said_num = said_written
                    .as_ref()
                    .and_then(|written| written[column].as_ref());
                same[row][column] = match (was_num, said_num) {
                    (Some(left), Some(right)) => left == right,
                    _ => {
                        was[row] == said[column]
                            || was_parts[row].said_by(&said_parts[column])
                            || was_num.is_some_and(|number| {
                                said_spoken
                                    .as_ref()
                                    .is_some_and(|words| number.said_by(words, column))
                            })
                            || said_num.is_some_and(|number| {
                                was_spoken
                                    .as_ref()
                                    .is_some_and(|words| number.said_by(words, row))
                            })
                    }
                };
                let found = if !expected[row].lies_apart_from(&decode[column]) {
                    was_parts[row]
                        .said_in(&said_parts[column..])
                        .filter(|&count| count >= 2)
                        .map(|count| (1, count, false))
                        .or_else(|| {
                            said_parts[column]
                                .said_in(&was_parts[row..])
                                .filter(|&count| count >= 2)
                                .map(|count| (count, 1, false))
                        })
                        .or_else(|| {
                            was_num
                                .zip(said_spoken.as_ref())
                                .and_then(|(number, words)| number.said_in(words, column))
                                .filter(|&count| count >= 2)
                                .map(|count| (1, count, false))
                        })
                        .or_else(|| {
                            said_num
                                .zip(was_spoken.as_ref())
                                .and_then(|(number, words)| number.said_in(words, row))
                                .filter(|&count| count >= 2)
                                .map(|count| (count, 1, false))
                        })
                        .or_else(|| {
                            said_in_pieces(&expected[row], &decode[column..])
                                .map(|count| (1, count, false))
                        })
                        .or_else(|| {
                            said_in_pieces(&decode[column], &expected[row..])
                                .map(|count| (count, 1, false))
                        })
                } else {
                    None
                };
                let Some((before, now, revised)) = found.or_else(|| {
                    SpokenParts::regrouped_name(&was_parts[row..], &said_parts[column..])
                }) else {
                    continue;
                };
                let spelling = Spelling {
                    expected: row..row + before,
                    decode: column..column + now,
                    revised,
                };
                if spelling.matches_audio(expected, decode) {
                    ending_at[row + before].push(spelling);
                }
            }
        }
        Self { same, ending_at }
    }
}

#[derive(Clone)]
struct Spelling {
    expected: Range<usize>,
    decode: Range<usize>,
    revised: bool,
}

impl Spelling {
    fn matches_audio(&self, expected: &[Word], decode: &[Word]) -> bool {
        let left = &expected[self.expected.clone()];
        let right = &decode[self.decode.clone()];
        if self.revised {
            return left[left.len() - 1].overlaps_past_drift(&right[right.len() - 1])
                && self.overlaps(expected, decode, Word::shares_audio);
        }
        Word::runs_match_audio(left, right)
    }

    fn overlaps(
        &self,
        expected: &[Word],
        decode: &[Word],
        shares: impl Fn(&Word, &Word) -> bool,
    ) -> bool {
        let left = &expected[self.expected.clone()];
        let right = &decode[self.decode.clone()];
        left.iter().all(|a| right.iter().any(|b| shares(a, b)))
            && right.iter().all(|b| left.iter().any(|a| shares(a, b)))
    }

    fn cost(&self) -> [usize; 3] {
        // Changing a suffix costs one substitution however many words spell the name.
        if self.revised { [1, 0, 0] } else { [0, 0, 1] }
    }
}

/// `said_again[at]`: how many `waiting` words the decode says again, in
/// order, from word `at` on. A decode word says one waiting word at most.
/// The two have the same spoken text and overlap in audio. Past `through`,
/// where the expected words end, their edges may drift apart. `spoken` and
/// `said` are the spoken text of `waiting` and `decode`.
fn said_again(
    waiting: &[Word],
    spoken: &[String],
    decode: &[Word],
    said: &[String],
    through: Option<u64>,
) -> Vec<usize> {
    let is_past = |now: &Word| {
        now.span
            .as_ref()
            .zip(through)
            .is_some_and(|(span, through)| span.start >= through)
    };
    let mut later = vec![0_usize; decode.len() + 1];
    for (word, spoken) in waiting.iter().zip(spoken).rev() {
        let mut row = vec![0_usize; decode.len() + 1];
        for at in (0..decode.len()).rev() {
            let now = &decode[at];
            let says = *spoken == said[at]
                && (word.shares_audio(now) || is_past(now) && !word.lies_apart_from(now));
            row[at] = (later[at + 1] + usize::from(says))
                .max(later[at])
                .max(row[at + 1]);
        }
        later = row;
    }
    later
}

/// `unlike[at]`: how many of `rows` words differ from the opening of the
/// decode from word `at`, by `differs(row, column)`. Decode words past the
/// match are free.
fn unlike_next(rows: usize, columns: usize, differs: impl Fn(usize, usize) -> bool) -> Vec<usize> {
    let mut after = vec![0_usize; columns + 1];
    for word in (0..rows).rev() {
        let mut row = vec![after[columns] + 1; columns + 1];
        for at in (0..columns).rev() {
            row[at] = (after[at + 1] + usize::from(differs(word, at)))
                .min(after[at] + 1)
                .min(row[at + 1] + 1);
        }
        after = row;
    }
    after
}

fn spoken_texts(words: &[Word]) -> Vec<String> {
    words.iter().map(|word| spoken(&word.text)).collect()
}
