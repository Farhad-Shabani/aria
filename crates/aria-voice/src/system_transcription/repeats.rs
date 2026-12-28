//! Which of your words only repeat the others, because the microphone heard
//! them from the loudspeakers. In doubt, a word is yours.

use std::collections::HashSet;
use std::ops::Range;
use std::time::Duration;

use aria_kit::audio::canonical_samples;

/// How long a loudspeaker's sound takes to reach the microphone, at most.
const ECHO: u64 = canonical_samples(Duration::from_millis(600));
/// Two decodes can place the same word this far apart.
const JITTER: u64 = canonical_samples(Duration::from_millis(300));
/// How far a word without a time can be from its estimated place.
const UNTIMED: u64 = canonical_samples(Duration::from_secs(3));
pub(super) const ECHO_REACH: u64 = ECHO + JITTER;
/// How long before one of your words the word it repeats can start.
pub(super) const REPEAT_REACH: u64 = ECHO_REACH + UNTIMED;
/// This many different words in a row prove that the microphone hears the
/// loudspeakers. An answer can repeat fewer of their words.
const PROOF: usize = 6;
/// Once that is proven, this many different words are enough.
pub(super) const LEAST: usize = 3;
/// The microphone can miss this many of their words in a row.
const MOST_LOST: usize = 3;

#[derive(Clone, Debug)]
pub(super) struct Said<'a> {
    pub(super) text: &'a str,
    /// In samples.
    pub(super) span: Range<u64>,
    /// Whether the words are in `span`, and not only near it.
    pub(super) is_timed: bool,
}

struct Word {
    letters: Vec<char>,
    from: u64,
    /// How far from `from` the word can start.
    doubt: u64,
    /// The index of the [`Said`] that has it.
    said: usize,
}

/// Whether an utterance of a running session mostly repeats `theirs`, the words
/// near it. Fewer than `least` different words never do. `has_echo` carries the
/// proof of an echo from one call to the next.
pub(super) fn is_live_repeat(
    yours: &Said<'_>,
    theirs: &[Said<'_>],
    least: usize,
    has_echo: &mut bool,
) -> bool {
    let (yours, theirs) = (words_of(std::slice::from_ref(yours)), words_of(theirs));
    let same = same_words(&yours, &theirs);
    let most = |words: usize| !yours.is_empty() && 3 * words >= 2 * yours.len();
    let different = different(&yours, &same);
    *has_echo |= different >= PROOF && most(same.len());
    *has_echo && different >= least && most(same.len())
}

/// For each of `yours`, whether all it says only repeats `theirs`. Both must be
/// in order of time.
pub(super) fn repeats(yours: &[Said<'_>], theirs: &[Said<'_>]) -> Vec<bool> {
    let words = words_of(yours);
    let repeated = repeated(&words, &words_of(theirs));
    let mut has_words = vec![false; yours.len()];
    let mut repeats = vec![true; yours.len()];
    for (word, is_repeated) in words.iter().zip(repeated) {
        has_words[word.said] = true;
        repeats[word.said] &= is_repeated;
    }
    // A lone mark goes with the words before it.
    for index in 0..repeats.len() {
        if !has_words[index] {
            repeats[index] = index > 0 && repeats[index - 1];
        }
    }
    repeats
}

fn words_of(said: &[Said<'_>]) -> Vec<Word> {
    let mut words = Vec::new();
    for (index, said) in said.iter().enumerate() {
        let letters: Vec<Vec<char>> = said
            .text
            .split_whitespace()
            .map(|word| {
                word.chars()
                    .filter(|letter| letter.is_alphanumeric())
                    .flat_map(char::to_lowercase)
                    .collect()
            })
            .filter(|letters: &Vec<char>| !letters.is_empty())
            .collect();
        let count = letters.len() as u64;
        let length = said.span.end.saturating_sub(said.span.start);
        let doubt = match (said.is_timed, count) {
            (false, _) => UNTIMED,
            (true, 1) => 0,
            (true, _) => (length / 4).min(UNTIMED),
        };
        words.extend(letters.into_iter().zip(0..).map(|(letters, place)| Word {
            letters,
            from: said.span.start + length * place / count,
            doubt,
            said: index,
        }));
    }
    words
}

fn repeated(yours: &[Word], theirs: &[Word]) -> Vec<bool> {
    let mut repeated = vec![false; yours.len()];
    let same = same_words(yours, theirs);
    let runs: Vec<_> = same
        .chunk_by(|&pair, &next| goes_on(yours, theirs, pair, next))
        .collect();
    // An answer can repeat a few of their words, so short runs count only when
    // some run proves the echo.
    if runs.iter().all(|run| different(yours, run) < PROOF) {
        return repeated;
    }
    // Where the words after the last run start.
    let mut settled = 0;
    for (index, run) in runs.iter().enumerate() {
        let (first, first_theirs) = run[0];
        let (last, last_theirs) = run[run.len() - 1];
        let next = runs
            .get(index + 1)
            .map_or((yours.len(), theirs.len()), |next| next[0]);
        if different(yours, run) >= LEAST {
            let before = garbled(&yours[settled..first], &theirs[..first_theirs], Near::End);
            let past = garbled(
                &yours[last + 1..next.0],
                &theirs[last_theirs + 1..next.1],
                Near::Start,
            );
            repeated[first - before..=last + past].fill(true);
        }
        settled = last + 1;
    }
    repeated
}

fn different(yours: &[Word], same: &[(usize, usize)]) -> usize {
    same.iter()
        .map(|&(your, _)| &yours[your].letters)
        .collect::<HashSet<_>>()
        .len()
}

fn goes_on(
    yours: &[Word],
    theirs: &[Word],
    (your, their): (usize, usize),
    (your_next, their_next): (usize, usize),
) -> bool {
    let own = &yours[your + 1..your_next];
    let lost = &theirs[their + 1..their_next];
    if own.is_empty() {
        lost.len() <= MOST_LOST
    } else {
        garbled(own, lost, Near::Start) == own.len()
    }
}

/// The most words that both have in the same order, as pairs of indexes.
fn same_words(yours: &[Word], theirs: &[Word]) -> Vec<(usize, usize)> {
    struct Pair {
        places: (usize, usize),
        before: Option<usize>,
    }
    let mut pairs: Vec<Pair> = Vec::new();
    // For each length, the pair that ends such a sequence earliest in `theirs`.
    let mut ends: Vec<usize> = Vec::new();
    let mut first = 0;
    for (your, word) in yours.iter().enumerate() {
        while theirs
            .get(first)
            .is_some_and(|their| their.from + REPEAT_REACH < word.from)
        {
            first += 1;
        }
        let near = theirs[first..]
            .iter()
            .take_while(|their| their.from <= word.from + JITTER + UNTIMED)
            .count();
        // Backward, so a sequence never has one of your words twice.
        for their in (first..first + near).rev() {
            if theirs[their].letters != word.letters || !is_in_time(word, &theirs[their]) {
                continue;
            }
            let length = ends.partition_point(|&end| pairs[end].places.1 < their);
            let before = length.checked_sub(1).map(|shorter| ends[shorter]);
            pairs.push(Pair {
                places: (your, their),
                before,
            });
            match ends.get_mut(length) {
                Some(end) => *end = pairs.len() - 1,
                None => ends.push(pairs.len() - 1),
            }
        }
    }
    let mut same = Vec::with_capacity(ends.len());
    let mut next = ends.last().copied();
    while let Some(pair) = next {
        same.push(pairs[pair].places);
        next = pairs[pair].before;
    }
    same.reverse();
    same
}

fn is_in_time(yours: &Word, theirs: &Word) -> bool {
    let doubt = yours.doubt.max(theirs.doubt);
    yours.from + JITTER + doubt >= theirs.from && yours.from <= theirs.from + ECHO_REACH + doubt
}

#[derive(Clone, Copy)]
enum Near {
    Start,
    End,
}

/// How many of `yours` are `theirs` misheard, counted from the `near` end.
fn garbled(yours: &[Word], theirs: &[Word], near: Near) -> usize {
    fn next(words: &[Word], taken: usize, count: usize, near: Near) -> Option<&[Word]> {
        match near {
            Near::Start => words.get(taken..taken + count),
            Near::End => words
                .len()
                .checked_sub(taken + count)
                .map(|from| &words[from..from + count]),
        }
    }
    let (mut own, mut heard) = (0, 0);
    loop {
        // A misheard word can come out as two, and two as one.
        let closest = [(1, 1), (2, 1), (1, 2)]
            .into_iter()
            .filter_map(|(count, their_count)| {
                let your = next(yours, own, count, near)?;
                let their = next(theirs, heard, their_count, near)?;
                let most = if (count, their_count) == (1, 1) {
                    1.0 / 2.0
                } else {
                    1.0 / 3.0
                };
                let difference = difference(your, their);
                (is_in_time(&your[0], &their[0]) && difference <= most).then_some((
                    difference,
                    count,
                    their_count,
                ))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let Some((_, count, their_count)) = closest else {
            return own;
        };
        own += count;
        heard += their_count;
    }
}

/// How much of the letters differ, from 0 to 1.
fn difference(yours: &[Word], theirs: &[Word]) -> f32 {
    let letters = |words: &[Word]| -> Vec<char> {
        words
            .iter()
            .flat_map(|word| word.letters.iter().copied())
            .collect()
    };
    let (yours, theirs) = (letters(yours), letters(theirs));
    let mut edits: Vec<usize> = (0..=theirs.len()).collect();
    for (row, your) in yours.iter().enumerate() {
        let mut diagonal = edits[0];
        edits[0] = row + 1;
        for (column, their) in theirs.iter().enumerate() {
            let changed = diagonal + usize::from(your != their);
            diagonal = edits[column + 1];
            edits[column + 1] = changed.min(diagonal + 1).min(edits[column] + 1);
        }
    }
    edits[theirs.len()] as f32 / yours.len().max(theirs.len()) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A quarter of a second a word, from `from` milliseconds on.
    fn timed(from: u64, text: &str) -> Vec<Said<'_>> {
        let sample = |ms| canonical_samples(Duration::from_millis(ms));
        text.split(' ')
            .zip(0..)
            .map(|(text, index)| Said {
                text,
                span: sample(from + index * 250)..sample(from + (index + 1) * 250),
                is_timed: true,
            })
            .collect()
    }

    fn untimed(from: u64, text: &str) -> Vec<Said<'_>> {
        let mut said = timed(from, text);
        for said in &mut said {
            said.is_timed = false;
        }
        said
    }

    fn left(yours: &[Said<'_>], theirs: &[Said<'_>]) -> String {
        let repeats = repeats(yours, theirs);
        yours
            .iter()
            .zip(repeats)
            .filter(|(_, is_repeat)| !is_repeat)
            .map(|(said, _)| said.text)
            .collect::<Vec<_>>()
            .join(" ")
    }

    const THEIRS: &str = "So the budget for next year is about ten percent higher.";

    #[test]
    fn an_echo_is_a_repeat_only_while_it_can_be_one() {
        for (after, is_left) in [(600, false), (2_000, true)] {
            let left = left(&timed(1_000 + after, THEIRS), &timed(1_000, THEIRS));
            assert_eq!(!left.is_empty(), is_left, "{after} ms after");
        }
        let before = left(&timed(1_000, THEIRS), &timed(3_000, THEIRS));
        assert_eq!(before, THEIRS, "they repeat you");
    }

    #[test]
    fn a_garbled_echo_is_a_repeat_to_its_last_word() {
        let theirs = timed(
            1_000,
            "Hello everyone, the quarterly numbers look good now.",
        );
        for yours in [
            "ello everyone the quarterly numbers luck good now",
            "Hello everyone the quarterly numbers good now",
            "Hello everyone the quarterly numbers look good know",
        ] {
            assert_eq!(left(&timed(1_300, yours), &theirs), "", "{yours}");
        }
        let split = timed(1_200, "Hello everyone the quarter ly numbers look good now");
        assert_eq!(left(&split, &theirs), "", "one word heard as two");
    }

    fn after_proof<'a>(late: u64, said: Vec<Said<'a>>) -> Vec<Said<'a>> {
        let proof = "Thanks everyone for coming here today.";
        [timed(late, proof), said].concat()
    }

    #[test]
    fn a_short_match_is_an_echo_only_where_there_is_one() {
        let theirs = timed(10_000, "How are you?");
        let yours = timed(10_500, "How are you?");
        assert_eq!(left(&yours, &theirs), "How are you?");
        let (theirs, yours) = (after_proof(0, theirs), after_proof(300, yours));
        assert_eq!(left(&yours, &theirs), "");
    }

    #[test]
    fn a_running_session_hides_fragments_once_one_proved_the_echo() {
        let sample = |ms| canonical_samples(Duration::from_millis(ms));
        let said = |from, text: &'static str| {
            let length = 250 * text.split(' ').count() as u64;
            Said {
                text,
                span: sample(from)..sample(from + length),
                is_timed: true,
            }
        };
        let mut has_echo = false;
        let their = [said(1_000, "the top"), said(1_500, "five")];
        let fragment = said(1_200, "the top");
        assert!(!is_live_repeat(&fragment, &their, 1, &mut has_echo));
        let long = said(9_300, "and then it gives you the longer name");
        let theirs = [said(9_000, "And then it gives you the longer name, blah.")];
        assert!(is_live_repeat(&long, &theirs, 1, &mut has_echo));
        assert!(is_live_repeat(&fragment, &their, 1, &mut has_echo));
        let is_kept = !is_live_repeat(&fragment, &their, LEAST, &mut has_echo);
        assert!(is_kept, "nothing brings it back");
        let own = said(1_200, "the top is where we should start");
        assert!(!is_live_repeat(&own, &their, 1, &mut has_echo));
    }

    #[test]
    fn your_own_words_stay_inside_and_around_an_echo() {
        let theirs = after_proof(0, timed(10_000, THEIRS));
        for (yours, own) in [
            (
                "So the budget for no wait about ten percent higher",
                "no wait",
            ),
            (
                "So the budget for next year is about sorry who are you",
                "sorry who are you",
            ),
            ("Yes the budget for next year is about", "Yes"),
        ] {
            assert_eq!(left(&after_proof(300, timed(10_200, yours)), &theirs), own);
        }
        let yours = "I think we should ask Maya about the plan first";
        assert_eq!(
            left(&after_proof(300, timed(10_200, yours)), &theirs),
            yours
        );
    }

    #[test]
    fn untimed_words_need_more_of_the_same_words() {
        let theirs = untimed(1_000, THEIRS);
        assert_eq!(left(&untimed(2_500, THEIRS), &theirs), "");
        assert_eq!(left(&timed(2_500, THEIRS), &theirs), "");
        let question = untimed(1_000, "Can you hear me?");
        assert_eq!(
            left(&untimed(2_500, "Can you hear me?"), &question),
            "Can you hear me?"
        );
        assert_eq!(left(&untimed(9_000, THEIRS), &theirs), THEIRS);
    }
}
