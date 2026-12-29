use std::{cell::LazyCell, ops::Range};

use super::{SpokenParts, SpokenWords, Word, WrittenNumber, said_in_pieces, spoken};

/// How a decode opens with words it was expected to say again.
pub(super) struct Opening {
    pub(super) words: usize,
    /// How many words differ between those and the expected ones.
    pub(super) revised: usize,
    /// A first word clipped by the window doesn't count as missing.
    pub(super) missing: usize,
    /// Earliest decode word matched to any expected word (one-to-one or spelling).
    pub(super) first_said: Option<usize>,
    /// Each one-to-one expected word said again, with the decode word saying it.
    pub(super) pairs: Vec<(usize, usize)>,
    pub(super) aligned_through: usize,
    pub(super) last_matched_end: Option<u64>,
    /// `unlike_next[at]`: how many words differ between `next` and the
    /// opening of the decode from word `at`. Decode words past it are free.
    pub(super) unlike_next: Vec<usize>,
}

#[derive(Clone, Copy)]
enum Alignment<'a> {
    Locate,
    Confirm {
        expected_before: &'a [Word],
        decode_before: &'a [Word],
    },
}

#[derive(Clone, Copy, Default)]
struct ClockShift {
    low: i128,
    high: i128,
}

fn rigid_shift(old_prev: &Word, new_prev: &Word, prior: ClockShift) -> Option<ClockShift> {
    let (p_old, p_new) = (old_prev.span.as_ref()?, new_prev.span.as_ref()?);
    if p_old.is_empty() || p_new.is_empty() {
        return None;
    }
    let drift = i128::from(Word::DRIFT);
    // In the prior word's shifted clock, this pair must still lie within DRIFT.
    let gap_right = i128::from(p_new.start) - (i128::from(p_old.end) + prior.high);
    let gap_left = (i128::from(p_old.start) + prior.low) - i128::from(p_new.end);
    if gap_right > drift || gap_left > drift {
        return None;
    }
    let start_shift = i128::from(p_new.start) - i128::from(p_old.start);
    let end_shift = i128::from(p_new.end) - i128::from(p_old.end);
    if start_shift.abs_diff(end_shift) <= u128::from(Word::DRIFT) {
        Some(ClockShift {
            low: start_shift.min(end_shift),
            high: start_shift.max(end_shift),
        })
    } else if start_shift > 0 && end_shift > 0 {
        let rigid = start_shift.min(end_shift);
        Some(ClockShift {
            low: rigid,
            high: rigid,
        })
    } else if start_shift < 0 && end_shift < 0 {
        let rigid = start_shift.max(end_shift);
        Some(ClockShift {
            low: rigid,
            high: rigid,
        })
    } else {
        Some(ClockShift::default())
    }
}

fn clock_shift(
    expected_before: &[Word],
    expected: &[Word],
    row: usize,
    decode_before: &[Word],
    decode: &[Word],
    column: usize,
    before_mid: i128,
) -> ClockShift {
    // Walk back through the immediately preceding word pairs (up to 4) to
    // track progressive frame-clock drift from an anchored word.
    let mut chain = Vec::with_capacity(4);
    let mut ri = row;
    let mut ci = column;
    while chain.len() < 4 {
        if ri > 0 && ci > 0 {
            ri -= 1;
            ci -= 1;
            chain.push((&expected[ri], &decode[ci]));
        } else if ri == 0 && ci == 0 {
            let rem = 4 - chain.len();
            let back = expected_before.len().min(decode_before.len()).min(rem);
            for k in 1..=back {
                chain.push((
                    &expected_before[expected_before.len() - k],
                    &decode_before[decode_before.len() - k],
                ));
            }
            break;
        } else {
            break;
        }
    }
    chain.reverse();
    let mut shift = ClockShift::default();
    let last_index = chain.len().saturating_sub(1);
    for (index, (o, n)) in chain.into_iter().enumerate() {
        let Some(next) = rigid_shift(o, n, shift) else {
            shift = ClockShift::default();
            continue;
        };
        shift = next;
        // If the immediate predecessor expanded rightward without crossing
        // this word's center, its right edge sets the boundary shift.
        if index == last_index
            && let (Some(p_old), Some(p_new)) = (&o.span, &n.span)
            && i128::from(p_new.end) <= before_mid + shift.high
        {
            let end_shift = i128::from(p_new.end) - i128::from(p_old.end);
            shift.high = shift.high.max(end_shift);
        }
    }
    shift
}

fn overlaps_center(
    before: &Range<u64>,
    after: &Range<u64>,
    left: Option<i128>,
    shift: ClockShift,
    continues: bool,
) -> bool {
    let before_start = i128::from(before.start) + shift.low;
    let before_end = i128::from(before.end) + shift.high;
    let start = before_start.max(left.unwrap_or(before_start));
    let shared_start = start.max(i128::from(after.start));
    let shared_end = before_end.min(i128::from(after.end));
    if shared_start >= shared_end {
        return false;
    }
    let before_mid = i128::from(u64::midpoint(before.start, before.end));
    let after_mid = i128::from(u64::midpoint(after.start, after.end));
    (before_mid + shift.high >= shared_start && before_mid + shift.low < shared_end)
        || (after_mid >= shared_start && after_mid < shared_end)
        || continues
}

impl Alignment<'_> {
    fn permits_revision(
        self,
        expected: &[Word],
        row: usize,
        decode: &[Word],
        column: usize,
    ) -> bool {
        let old = &expected[row];
        let new = &decode[column];
        let Self::Confirm {
            expected_before,
            decode_before,
        } = self
        else {
            // A whole word inside a gap between measured words was omitted,
            // not reworded. The opening timestamp alone can drift.
            let (Some(left), Some(before), Some(after)) = (
                decode[..column].last().and_then(Word::source),
                old.source(),
                new.source(),
            ) else {
                return true;
            };
            return before.is_empty() || before.start < left.end || after.start < before.end;
        };
        let (Some(before), Some(after)) = (&old.span, &new.span) else {
            return true;
        };
        if before.is_empty() || after.is_empty() {
            return false;
        }
        // Retiming the previous word can claim audio but cannot move this word's center.
        let left = decode[..column]
            .last()
            .or_else(|| decode_before.last())
            .and_then(|word| word.span.as_ref())
            .map(|span| i128::from(span.end));
        let continues = new.continues_word(old);
        if overlaps_center(before, after, left, ClockShift::default(), continues) {
            return true;
        }
        let before_mid = i128::from(u64::midpoint(before.start, before.end));
        let shift = clock_shift(
            expected_before,
            expected,
            row,
            decode_before,
            decode,
            column,
            before_mid,
        );
        overlaps_center(before, after, left, shift, continues)
    }
}

impl Opening {
    /// The waiting words that `said` spells out only in part, as "two nine"
    /// for `209`.
    pub(super) fn partial_spellings(&self, waiting: &[Word], said: &[Word]) -> Vec<usize> {
        let is_partial = |row: usize, at: usize| {
            let old = &waiting[row];
            if !old.covers(&said[at]) || old.says_same(&said[at]) {
                return false;
            }
            // A substitution can pair the last surviving part with the entire
            // spelling, leaving the other parts as apparent insertions.
            let from = at - old.trailing_covered(&said[..at]);
            let count = said[from..]
                .iter()
                .take_while(|word| old.covers(word))
                .count();
            old.includes_fragments(&said[from..from + count]) == count
        };
        let partial = self.pairs.iter().filter(|&&(row, at)| is_partial(row, at));
        partial.map(|&(row, _)| row).collect()
    }

    pub(super) fn delivered(
        delivered: &[Word],
        clipped: bool,
        waiting: &[Word],
        heard: &[Word],
        cut: Option<u64>,
    ) -> Self {
        let mut line = LineUp::new(delivered, heard);
        // A partial spelling can locate already typed text. Count it as a
        // revision, not a confirmation, and still align the words after it.
        for (row, word) in delivered.iter().enumerate() {
            for at in 0..heard.len().saturating_sub(1) {
                let count = word.includes_fragments(&heard[at..]);
                if count > 0 {
                    line.spellings.ending_at[row + 1].push(Spelling {
                        expected: row..row + 1,
                        decode: at..at + count,
                        revised: true,
                    });
                }
            }
        }
        Self::align(&line, clipped, waiting, cut, Alignment::Locate)
    }

    pub(super) fn waiting(
        candidate: &[Word],
        words_out: usize,
        current: &[Word],
        first_new: usize,
        through: Option<u64>,
    ) -> Self {
        let (expected_before, waiting) = candidate.split_at(words_out);
        let (placed, said) = current.split_at(first_new);
        let line = LineUp::new(waiting, said);
        let mut opening = Self::align(
            &line,
            false,
            &[],
            None,
            Alignment::Confirm {
                expected_before,
                decode_before: placed,
            },
        );
        if opening.missing != 0
            && through.is_none_or(|end| {
                said.first()
                    .and_then(|w| w.span.as_ref())
                    .is_some_and(|s| s.end > end)
            })
            && line.all_reheard()
        {
            opening.missing = 0;
        }
        opening
    }
}

impl LineUp<'_> {
    // Consume the anchor and the revision together. Both edges of the
    // unchanged word must support the shift, not just their shared boundary.
    fn shifted_pair(&self, row: usize, at: usize) -> bool {
        let ([first, second, ..], [now, next, ..]) = (&self.expected[row..], &self.decode[at..])
        else {
            return false;
        };
        let (Some(left), Some(right), Some(new_left), Some(new_right)) =
            (&first.span, &second.span, &now.span, &next.span)
        else {
            return false;
        };
        if left.end != right.start || new_left.end != new_right.start {
            return false;
        }
        let (anchor, moved, before, after) = match (
            self.spellings.same[row][at],
            self.spellings.same[row + 1][at + 1],
        ) {
            (true, false) if !first.lies_apart_from(now) => (left, new_left, right, new_right),
            (false, true) if !second.lies_apart_from(next) => (right, new_right, left, new_left),
            _ => return false,
        };
        let center = i128::from(u64::midpoint(before.start, before.end));
        let target = i128::from(after.start)..i128::from(after.end);
        !anchor.is_empty()
            && !moved.is_empty()
            && before.start.max(after.start) < before.end.min(after.end)
            && target.contains(&(center + i128::from(moved.start) - i128::from(anchor.start)))
            && target.contains(&(center + i128::from(moved.end) - i128::from(anchor.end)))
    }

    fn all_reheard(&self) -> bool {
        // Unlike placement, recovering words between matches costs nothing.
        // The earliest end of each matched prefix leaves every later match open.
        fn keep_earliest(end: &mut Option<usize>, at: usize) {
            if end.is_none_or(|previous| at < previous) {
                *end = Some(at);
            }
        }

        let (waiting, said) = (self.expected, self.decode);
        let mut ends = vec![None; waiting.len() + 1];
        ends[0] = Some(0);
        for (row, old) in waiting.iter().enumerate() {
            for s in &self.spellings.ending_at[row + 1] {
                if !s.revised
                    && ends[s.expected.start].is_some_and(|start| start <= s.decode.start)
                    && s.overlaps(waiting, said, Word::shares_audio)
                {
                    keep_earliest(&mut ends[row + 1], s.decode.end);
                }
            }
            let Some(start) = ends[row] else {
                continue;
            };
            for (at, new) in said.iter().enumerate().skip(start) {
                if self.shifted_pair(row, at) {
                    keep_earliest(&mut ends[row + 2], at + 2);
                }
                if !old.shares_audio(new) {
                    continue;
                }
                let count = if !self.was[row].is_empty() && self.spellings.same[row][at] {
                    1
                } else {
                    new.includes_fragments(&waiting[row..])
                };
                if count != 0 {
                    keep_earliest(&mut ends[row + count], at + 1);
                }
            }
        }
        ends[waiting.len()].is_some()
    }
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
    /// Break ties in favor of a revised spelling over an unexplained edit.
    /// Then prefer the closest match to `next` and leave as few words as
    /// possible from before `cut`. Those words were already delivered.
    /// Next, penalize pairs farther apart than timestamps can drift.
    /// Prefer fewer spellings because a speaker may spell a word after
    /// saying it. If still tied, take the longer opening.
    pub(super) fn of(
        expected: &[Word],
        clipped: bool,
        next: &[Word],
        decode: &[Word],
        cut: Option<u64>,
    ) -> Self {
        Self::align(
            &LineUp::new(expected, decode),
            clipped,
            next,
            cut,
            Alignment::Locate,
        )
    }

    fn align(
        line: &LineUp<'_>,
        clipped: bool,
        next: &[Word],
        cut: Option<u64>,
        purpose: Alignment<'_>,
    ) -> Self {
        let (expected, decode) = (line.expected, line.decode);
        let LineUp {
            said, spellings, ..
        } = line;
        let (rows, columns) = (expected.len(), decode.len());
        let next_spoken = spoken_texts(next);
        let after = unlike_next(next, &next_spoken, decode, said);
        let fragments = clipped
            .then(|| ClippedEnd::find(line, &after))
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

        let unpaired = [1, 1, 0, 0];
        let paired = |row: usize, column: usize| {
            let differs = !spellings.same[row][column];
            let (old, new) = (&expected[row], &decode[column]);
            if differs && !purpose.permits_revision(expected, row, decode, column) {
                return None;
            }
            let apart = old.lies_apart_from(new);
            let penalized_apart = apart && matches!(purpose, Alignment::Locate);
            let edits = usize::from(differs) + usize::from(differs && penalized_apart);
            Some([edits, edits, usize::from(penalized_apart), 0])
        };
        let add = |cost: [usize; 4], step: [usize; 4]| std::array::from_fn(|i| cost[i] + step[i]);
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
        let mut cost = vec![vec![[0_usize; 4]; columns + 1]; rows + 1];
        for column in 1..=columns {
            cost[0][column] = add(cost[0][column - 1], unpaired);
        }
        for row in 1..=rows {
            for column in 0..=columns {
                let mut best = add(cost[row - 1][column], unpaired);
                if column > 0 {
                    best = best.min(add(cost[row][column - 1], unpaired));
                    if let Some(step) = paired(row - 1, column - 1) {
                        best = best.min(add(cost[row - 1][column - 1], step));
                    }
                }
                if row == 1 && clipped {
                    best = best.min(cost[0][column]);
                    if fragments == Some(column) {
                        best = [0; 4];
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
                let [revised, unexplained, apart, spellings] = cost[rows][column];
                (
                    revised,
                    unexplained,
                    after[column],
                    early[column],
                    apart,
                    spellings,
                    std::cmp::Reverse(column),
                )
            })
            .unwrap_or(0);

        let mut pairs = Vec::new();
        let mut aligned_through = 0;
        let mut first_said = None;
        let mut last_matched_end = None;
        let (mut row, mut column) = (rows, words);
        let mut missing = 0;
        while row > 0 {
            let end = row;
            let matched;
            let here = cost[row][column];
            let at_end = row == rows;
            if column > 0
                && let Some(step) = paired(row - 1, column - 1)
                && here == add(cost[row - 1][column - 1], step)
            {
                row -= 1;
                column -= 1;
                matched =
                    spellings.same[row][column] && expected[row].shares_audio(&decode[column]);
                if spellings.same[row][column] && at_end {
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
                matched = !s.revised && s.overlaps(expected, decode, Word::shares_audio);
                if !s.revised && at_end {
                    last_matched_end = decode[s.decode.end - 1].span.as_ref().map(|span| span.end);
                }
                row = s.expected.start;
                column = s.decode.start;
                first_said = Some(column);
            } else if here == add(cost[row - 1][column], unpaired) {
                row -= 1;
                missing += 1;
                matched = false;
            } else {
                column -= 1;
                continue;
            }
            if matched && aligned_through == 0 {
                aligned_through = end;
            }
        }
        pairs.reverse();
        Self {
            words,
            revised: cost[rows][words][0],
            missing,
            first_said,
            pairs,
            aligned_through,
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
    fn find(line: &LineUp<'_>, unlike: &[usize]) -> Option<Self> {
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
        unlike[..fit.end]
            .iter()
            .all(|&before| before >= unlike[fit.end])
            .then_some(fit)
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
                    expected[row]
                        .spelling_in(&was_parts[row], &decode[column..], &said_parts[column..])
                        .filter(|&count| count >= 2)
                        .map(|count| (1, count, false))
                        .or_else(|| {
                            decode[column]
                                .spelling_in(
                                    &said_parts[column],
                                    &expected[row..],
                                    &was_parts[row..],
                                )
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
                        .or_else(|| {
                            was_parts[row]
                                .joined_from(&said_parts[column..])
                                .filter(|&count| {
                                    let pieces = &decode[column..column + count];
                                    pieces.iter().all(|word| word.shares_audio(&expected[row]))
                                })
                                .map(|count| (1, count, false))
                        })
                        .or_else(|| {
                            said_parts[column]
                                .joined_from(&was_parts[row..])
                                .filter(|&count| {
                                    let pieces = &expected[row..row + count];
                                    pieces.iter().all(|word| word.shares_audio(&decode[column]))
                                })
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

    fn cost(&self) -> [usize; 4] {
        // Changing a suffix costs one substitution however many words spell the name.
        if self.revised {
            [1, 0, 0, 0]
        } else {
            [0, 0, 0, 1]
        }
    }
}

/// Each entry counts ordered, one-to-one matches from that position in `decode`.
/// Without timestamps, a spelling must still leave waiting words intact.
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
                && (word.shares_audio(now)
                    || word.span.is_none() && now.span.is_none()
                    || is_past(now) && !word.lies_apart_from(now));
            row[at] = (later[at + 1] + usize::from(says))
                .max(later[at])
                .max(row[at + 1]);
        }
        later = row;
    }
    later
}

// A dropped word must not consume a waiting phrase just because its spelling changed.
fn unlike_next(next: &[Word], spoken: &[String], decode: &[Word], said: &[String]) -> Vec<usize> {
    let (rows, columns) = (next.len(), decode.len());
    if rows == 0 {
        return vec![0; columns + 1];
    }
    let spellings = Spellings::of(next, spoken, decode, said);
    let mut later = vec![0; columns + 1];
    let mut row = vec![0; columns + 1];
    let mut grouped = vec![Vec::new(); rows];
    for end in (1..=rows).rev() {
        for spelling in &spellings.ending_at[end] {
            if !spelling.revised {
                grouped[spelling.expected.start]
                    .push((spelling.decode.start, later[spelling.decode.end]));
            }
        }
        row.fill(later[columns] + 1);
        for &(at, cost) in &grouped[end - 1] {
            row[at] = row[at].min(cost);
        }
        for at in (0..columns).rev() {
            row[at] = row[at]
                .min(later[at + 1] + usize::from(!spellings.same[end - 1][at]))
                .min(later[at] + 1)
                .min(row[at + 1] + 1);
        }
        std::mem::swap(&mut later, &mut row);
    }
    later
}

fn spoken_texts(words: &[Word]) -> Vec<String> {
    words.iter().map(|word| spoken(&word.text)).collect()
}
