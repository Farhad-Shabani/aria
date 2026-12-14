use std::{cell::LazyCell, ops::Range};

use super::{Agreement, SpokenParts, Word, spoken};

/// How a decode opens with words it was expected to say again.
pub(super) struct Opening {
    pub(super) words: usize,
    /// How many words differ between those and the expected ones.
    pub(super) revised: usize,
    /// Each expected word said again, with the decode word saying it.
    pub(super) pairs: Vec<(usize, usize)>,
    /// `unlike_next[at]`: how many words differ between `next` and the
    /// opening of the decode from word `at`. Decode words past it are free.
    pub(super) unlike_next: Vec<usize>,
}

impl Opening {
    /// Lines `decode` up with `expected`, in order, so the fewest words
    /// differ. A `clipped` first word may be missing at no cost, and so may
    /// the decode words its end was heard as ([`ClippedEnd`]). A timed
    /// word doesn't differ from timed words that spell it out over its
    /// audio, as `2-step` and "two dash step", nor `1` from "one". Decode
    /// words don't spell out the last expected word when a word of `next`
    /// needs one of them to be said again ([`said_again`]). The "I" of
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
        let spelled = [0, 0, 1];
        let paired = |row: usize, column: usize| {
            [
                usize::from(!spellings.same[row][column]),
                usize::from(expected[row].lies_apart_from(&decode[column])),
                0,
            ]
        };
        let add = |cost: [usize; 3], step: [usize; 3]| {
            [cost[0] + step[0], cost[1] + step[1], cost[2] + step[2]]
        };
        // A spelling costs no differing word, so it would outrank a waiting
        // word the decode says again.
        let confirmed = LazyCell::new(|| said_again(next, &next_spoken, decode, said));
        let costs_waiting = |run: Range<usize>| confirmed[run.start] > confirmed[run.end];
        let spelled_by = |row: usize, column: usize| {
            let count = spellings.split[row - 1][column];
            let stands = count > 0 && !(row == rows && costs_waiting(column - count..column));
            stands.then_some(count)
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
                if let Some(count) = spelled_by(row, column) {
                    best = best.min(add(cost[row - 1][column - count], spelled));
                }
                if column > 0
                    && let count @ 1.. = spellings.joined[column - 1][row]
                {
                    best = best.min(add(cost[row - count][column - 1], spelled));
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
        let (mut row, mut column) = (rows, words);
        while row > 0 {
            let here = cost[row][column];
            if column > 0 && here == add(cost[row - 1][column - 1], paired(row - 1, column - 1)) {
                row -= 1;
                column -= 1;
                pairs.push((row, column));
            } else if row == 1 && clipped && (here == cost[0][column] || fragments == Some(column))
            {
                break;
            } else if let Some(count) = spelled_by(row, column)
                && here == add(cost[row - 1][column - count], spelled)
            {
                row -= 1;
                column -= count;
                pairs.push((row, column));
            } else if column > 0
                && let count @ 1.. = spellings.joined[column - 1][row]
                && here == add(cost[row - count][column - 1], spelled)
            {
                row -= count;
                column -= 1;
                pairs.push((row, column));
            } else if here == add(cost[row - 1][column], unpaired) {
                row -= 1;
            } else {
                column -= 1;
            }
        }
        pairs.reverse();
        Self {
            words,
            revised: cost[rows][words][0],
            pairs,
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
        for (end, &count) in line.spellings.split[row]
            .iter()
            .enumerate()
            .skip(column + 2)
        {
            if count == end - column
                && line.decode[column..end]
                    .iter()
                    .all(|said| was.overlaps_past_drift(said))
            {
                steps.push((row + 1, end));
            }
        }
        for (through, &count) in line.spellings.joined[column]
            .iter()
            .enumerate()
            .skip(row + 2)
        {
            if count == through - row
                && line.expected[row..through]
                    .iter()
                    .all(|was| was.overlaps_past_drift(said))
            {
                steps.push((through, column + 1));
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
    /// `split[row][column]`: how many decode words ending before `column`
    /// say expected word `row`. Zero when none do.
    split: Vec<Vec<usize>>,
    /// `joined[column][row]`: how many expected words ending before `row`
    /// decode word `column` says. Zero when none do.
    joined: Vec<Vec<usize>>,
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
        let (rows, columns) = (expected.len(), decode.len());
        let mut same = vec![vec![false; columns]; rows];
        let mut split = vec![vec![0_usize; columns + 1]; rows];
        let mut joined = vec![vec![0_usize; rows + 1]; columns];
        for row in 0..rows {
            for column in 0..columns {
                let said_in = was_parts[row].said_in(&said_parts[column..]);
                same[row][column] = was[row] == said[column] || said_in == Some(1);
                let several = |count: &usize| *count > 1;
                if let Some(count) = said_in.filter(several)
                    && shares_audio(&expected[row], &decode[column..column + count])
                {
                    // "slash" also names the `/` that "forward slash" names,
                    // so a shorter run can end where a longer one does.
                    split[row][column + count] = split[row][column + count].max(count);
                }
                if let Some(count) = says_several(
                    &decode[column],
                    &said_parts[column],
                    &expected[row..],
                    &was_parts[row..],
                ) {
                    joined[column][row + count] = count;
                }
            }
        }
        Self {
            same,
            split,
            joined,
        }
    }
}

/// How many words of `run`, from the first and more than one, `word`
/// says over their audio, as `TLDR` says "T L D R". `parts` are the
/// spoken parts of `run`.
fn says_several(
    word: &Word,
    spoken: &SpokenParts,
    run: &[Word],
    parts: &[SpokenParts],
) -> Option<usize> {
    let count = spoken.said_in(parts).filter(|&count| count > 1)?;
    shares_audio(word, &run[..count]).then_some(count)
}

/// `said_again[at]`: how many `waiting` words the decode says again, in
/// order, from word `at` on. A decode word says one waiting word at most.
/// The two have the same spoken text and overlap in audio. `spoken` and
/// `said` are the spoken text of `waiting` and `decode`.
fn said_again(waiting: &[Word], spoken: &[String], decode: &[Word], said: &[String]) -> Vec<usize> {
    let mut later = vec![0_usize; decode.len() + 1];
    for (word, spoken) in waiting.iter().zip(spoken).rev() {
        let mut row = vec![0_usize; decode.len() + 1];
        for at in (0..decode.len()).rev() {
            let says = *spoken == said[at] && shares_audio(word, &decode[at..=at]);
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

fn unmerge(current: &[Word], last: &Word, waiting: &[Word]) -> Option<(usize, Vec<Word>)> {
    let run = || std::iter::once(last).chain(waiting);
    let parts: Vec<_> = run().map(|word| SpokenParts::of(&word.text)).collect();
    current.iter().enumerate().find_map(|(at, merged)| {
        let count = SpokenParts::of(&merged.text).said_in(&parts)?;
        if count < 2
            || !shares_audio(merged, std::slice::from_ref(last))
            || !shares_audio(merged, &waiting[..count - 1])
        {
            return None;
        }
        let mut words: Vec<_> = run().take(count).cloned().collect();
        let last = words.pop()?.with_marks_of(merged);
        words.push(last);
        Some((at, words))
    })
}

#[derive(Default)]
pub(super) struct Decode {
    pub(super) words: Vec<Word>,
    extension: Option<Extension>,
}

#[derive(Clone)]
struct Extension {
    at: usize,
    replaces: usize,
    whole: Word,
}

impl From<Vec<Word>> for Decode {
    fn from(words: Vec<Word>) -> Self {
        Self {
            words,
            extension: None,
        }
    }
}

impl Decode {
    pub(super) fn split_extension(&mut self, delivered: &[Word], cut: u64) {
        let Some(through) = delivered
            .last()
            .and_then(|word| word.span.as_ref())
            .map(|span| span.end)
        else {
            return;
        };
        let start = through.max(cut);
        for (at, joined) in self.words.iter_mut().enumerate() {
            let Some(said) = &joined.span else { continue };
            // Timing drift alone can move a repeated word across the boundary.
            if said.start + Word::DRIFT >= through
                || said.end <= start + Word::DRIFT
                || !joined.text.contains('.')
            {
                continue;
            }
            if let Some((tail, rest)) = extension(joined, delivered) {
                let suffix = Word::new(rest, Some(start..said.end));
                self.extension = Some(Extension {
                    at: at + tail.len(),
                    replaces: tail.len(),
                    whole: std::mem::replace(joined, suffix),
                });
                self.words.splice(at..at, tail.iter().cloned());
                break;
            }
        }
    }

    pub(super) fn split_merged(&mut self, agreement: &Agreement) {
        if self.extension.is_some() {
            return;
        }
        let Some(last) = agreement.delivered.last() else {
            return;
        };
        let waiting = agreement.waiting();
        let pending = agreement.candidate.extension.as_ref();
        if !waiting.is_empty()
            && pending.is_none_or(|extension| extension.at != agreement.emitted)
            && let Some((at, words)) = unmerge(&self.words, last, waiting)
        {
            self.words.splice(at..=at, words);
        } else {
            self.split_extension(&agreement.delivered, agreement.start);
        }
    }

    pub(super) fn discard_before(&mut self, at: usize) {
        self.words.drain(..at);
        self.extension = self.extension.take().and_then(|mut extension| {
            extension.at = extension.at.checked_sub(at)?;
            Some(extension)
        });
    }

    pub(super) fn restore_prefix(&mut self, previous: &Self, count: usize) {
        self.words
            .splice(..0, previous.words[..count].iter().cloned());
        if let Some(extension) = &mut self.extension {
            extension.at += count;
        } else if let Some(extension) = &previous.extension
            && extension.at < count
        {
            self.extension = Some(extension.clone());
        }
    }

    pub(super) fn record(
        &mut self,
        range: Range<usize>,
        delivered: &mut Vec<Word>,
        carried: &mut usize,
    ) {
        let mut words = &self.words[range.clone()];
        // Later decodes say the joined word as one, so it replaces its separately delivered stem.
        if let Some(extension) = self
            .extension
            .take_if(|extension| extension.at == range.start)
        {
            delivered.truncate(delivered.len().saturating_sub(extension.replaces));
            *carried = (*carried).min(delivered.len());
            delivered.push(extension.whole);
            words = &words[1..];
        }
        delivered.extend_from_slice(words);
    }
}

fn extension<'a, 'b>(joined: &'a Word, delivered: &'b [Word]) -> Option<(&'b [Word], &'a str)> {
    let heard = delivered
        .iter()
        .rev()
        .take_while(|word| shares_audio(joined, std::slice::from_ref(word)))
        .count();
    let whole = SpokenParts::of(&joined.text);
    let (tail, rest) = (1..=heard).find_map(|count| {
        let (before, tail) = delivered.split_at(delivered.len() - count);
        // A repeated letter can match the wrong end of a spelled name.
        if before
            .last()
            .is_some_and(|word| word.overlaps_past_drift(joined))
        {
            return None;
        }
        let parts: Vec<SpokenParts> = tail
            .iter()
            .map(|word| SpokenParts::of(&word.text))
            .collect();
        Some((tail, whole.rest_after(&parts)?))
    })?;
    let (opened, rest) = joined.text.split_at(joined.text.len() - rest.len());
    let extension = if opened.ends_with('.') {
        rest
    } else {
        rest.strip_prefix('.')?
    };
    if !extension.starts_with(char::is_alphanumeric)
        || !tail
            .iter()
            .all(|word| word.text.ends_with(char::is_alphanumeric))
    {
        return None;
    }
    Some((tail, rest))
}

fn spoken_texts(words: &[Word]) -> Vec<String> {
    words.iter().map(|word| spoken(&word.text)).collect()
}

/// Whether every word of `run` overlaps the audio of `whole`. Letters timed
/// past a typed "QA" spell a second "QA".
fn shares_audio(whole: &Word, run: &[Word]) -> bool {
    whole.span.as_ref().is_some_and(|whole| {
        run.iter().all(|word| {
            word.span
                .as_ref()
                .is_some_and(|word| word.start < whole.end && whole.start < word.end)
        })
    })
}
