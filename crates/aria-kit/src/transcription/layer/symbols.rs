//! The spoken-symbols correction step: "user underscore id" → `user_id`.

use std::borrow::Cow;
use std::ops::Range;

use super::VocabularyMatcher;
use super::claim::{Claimed, Place, Word};
use super::correction::{JoinContext, Writing};
use super::deferred::MAX_DEFERRED_WORDS;
use super::letter_words::is_spelled_by_one_letter_words;
use super::number_words::is_number_word;
use super::symbol_words::{
    Joins, MIN_SPELLED_SUFFIX, SymbolName, begins_a_longer_suffix, is_country_after, is_dot_name,
    is_one_word_name, is_suffix, is_symbol, joins_always, leading_name, opens_a_join_after,
    opens_a_name,
};
use super::vocabulary::{OPENING_MARKS, built_in, is_english};

/// Claims each run of words that symbols join: "user underscore id" →
/// `user_id`.
///
/// Returns the start of each claim that opens with a symbol glued to no
/// word before it, as `--amend` in `git commit --amend`.
pub(super) fn claim<'a>(
    text: &str,
    reading: JoinContext<'_>,
    claimed: &mut Claimed<'a>,
) -> Vec<usize> {
    let (mut words, mut names) = merge_names(text, claimed.take_words(), reading.phrases);
    let glues = glues(text, &mut words, &mut names, reading).glues;
    let link = |index: usize| glues.get(index).copied().flatten().and_then(Glue::between);
    // A known name's number is whole. Joined to numbers after it, the
    // name comes apart, unless they make a version of it: `v2.5`, but `P
    // 2/4` and `V 8.5/10`.
    let name_before_more = |index: usize| {
        let name = words[index].known_name.as_ref()?;
        let number = |at: usize| words.get(at).and_then(|word| number_in(text, word));
        let mut more = String::new();
        let mut at = index + 1;
        while let Some((symbol, number)) = link(at).zip(number(at + 1)) {
            more.push_str(symbol);
            more.push_str(number);
            at += 2;
        }
        (!more.is_empty()).then(|| match name.typed_before(&more) {
            Some(named) => NameBefore::Stays(named),
            None => NameBefore::ComesApart(name.typed_apart()),
        })
    };
    let comes_apart =
        |index: usize| matches!(name_before_more(index), Some(NameBefore::ComesApart(_)));
    let in_joined_form = |index: usize| {
        let pair = |at: usize| {
            link(at).is_some()
                && (words[at - 1].joined.is_some() || comes_apart(at - 1))
                && words[at + 1].joined.is_some()
        };
        (index >= 2 && pair(index - 1)) || (index + 2 < words.len() && pair(index + 1))
    };
    let word_typed = |index: usize| match (name_before_more(index), &words[index].joined) {
        (Some(NameBefore::Stays(typed) | NameBefore::ComesApart(typed)), _) => Cow::Owned(typed),
        // A name's joined form is its number alone, so a name never types it.
        (None, Some(joined)) if words[index].known_name.is_none() && in_joined_form(index) => {
            Cow::Borrowed(joined.as_ref())
        }
        _ => Cow::Borrowed(words[index].typed(text)),
    };
    let mut apart = Vec::new();
    let mut index = 0;
    while index < words.len() {
        if glues[index] == Some(Glue::Neither) || prefix_run_alone(text, &words, &names, index) {
            let span = words[index].span.clone();
            apart.push(span.start);
            claimed.push(Word::claimed(span, Cow::Owned(typed(names[index]))));
            index += 1;
            continue;
        }
        let opening = match glues[index] {
            Some(Glue::After(opening)) => Some(opening),
            _ => None,
        };
        let opens = opening.is_some();
        let first = index + usize::from(opens);
        let mut last = first;
        while link(last + 1).is_some() {
            last += 2;
        }
        let closing = glues.get(last + 1) == Some(&Some(Glue::Before));
        if last == index && !closing {
            claimed.push(words[index].clone());
            index += 1;
            continue;
        }
        let mut typed_run = opening.unwrap_or_default().to_owned();
        typed_run.push_str(&word_typed(first));
        let mut name_ends = Vec::new();
        for at in (first + 1..last).step_by(2) {
            typed_run.push_str(link(at).unwrap_or_default());
            typed_run.push_str(&word_typed(at + 1));
            name_ends.push(typed_run.len());
        }
        if closing {
            last += 1;
            typed_run.push_str(&typed(names[last]));
        }
        let span = words[index].span.start..words[last].span.end;
        if opens {
            apart.push(span.start);
        }
        // A word typed earlier keeps the spelling it was typed in.
        if words[first].span.start >= reading.typed_len {
            typed_run = spelled_as_listed(typed_run, &name_ends, reading.vocabulary);
        }
        claimed.push(Word::claimed(span, Cow::Owned(typed_run)));
        index = last + 1;
    }
    apart
}

/// `typed_run` with its listed spelling: the whole run's, or else that of
/// the longest name it opens with, which a stream types before the rest
/// is said: `About.html` in "about dot html dot html". `name_ends` is
/// where each such name may end.
fn spelled_as_listed(
    typed_run: String,
    name_ends: &[usize],
    vocabulary: &VocabularyMatcher,
) -> String {
    if let Some(listed) = listed_spelling(&typed_run, vocabulary) {
        return listed;
    }
    name_ends
        .iter()
        .rev()
        .filter(|&&end| end < typed_run.len())
        .find_map(|&end| {
            let listed = listed_spelling(&typed_run[..end], vocabulary)?;
            Some(listed + &typed_run[end..])
        })
        .unwrap_or(typed_run)
}

/// `typed` as the vocabulary lists it, when the joined words spell a
/// listed name: "cargo dot t o m l" → `Cargo.toml`. The vocabulary's own
/// forms miss a suffix said letter by letter.
fn listed_spelling(typed: &str, vocabulary: &VocabularyMatcher) -> Option<String> {
    let (word, marks) = split_marks(typed);
    let name = word.trim_start_matches(OPENING_MARKS);
    let opening = &word[..word.len() - name.len()];
    let listed = vocabulary.spelling_of_name(name)?;
    Some(format!("{opening}{listed}{marks}"))
}

/// Whether `corrected`, typed after the word `typed_before`, opens on a
/// period that starts a word of its own, as `.rs` after "ends with".
///
/// A period the correction typed where `heard` said a word stands apart,
/// since its join would have typed it joined. One the recognizer wrote
/// stands apart after a function word, a count, or a symbol's name. After
/// any other word it may go on a name cut between segments, as `.com`
/// after `example` or `.pdf` after `report2`. It goes on any word it
/// makes a listed name with, as `.html` after `about`.
pub(super) fn period_opens_a_word(
    typed_before: Option<&str>,
    corrected: &str,
    heard: &str,
    vocabulary: &VocabularyMatcher,
    starts_phrase: impl FnOnce() -> bool,
) -> bool {
    let Some(word) = corrected.trim_start().strip_prefix('.') else {
        return false;
    };
    if !word.starts_with(char::is_alphanumeric) {
        return false;
    }
    let heard = heard.trim_start();
    if !heard.starts_with('.') || starts_phrase() {
        return true;
    }
    let digit = |c: char| c.is_ascii_digit();
    let suffix = split_marks(word.split_whitespace().next().unwrap_or_default()).0;
    typed_before.is_some_and(|before| {
        let name = format!("{}.{suffix}", before.trim_start_matches(OPENING_MARKS));
        if vocabulary.spelling_of_name(&name).is_some() {
            return false;
        }
        match before.chars().all(digit) {
            true => !word.starts_with(digit),
            false => {
                is_function_word(before)
                    || is_number_word(&before.to_lowercase())
                    || is_one_word_name(before)
            }
        }
    })
}

/// Defers a symbol at the end that the next text may join: "user
/// underscore" types `user` and defers "underscore".
///
/// The word before defers too when it has a joined form, as "two" in "two
/// dot". A name the text ends partway through defers whole: "back". So
/// does each [`Reading`] that isn't settled: "r" in "press dot r", and
/// "example" in "www dot example".
pub(super) fn defer(text: &str, reading: JoinContext<'_>, claimed: &mut Claimed<'_>) {
    let heard = claimed.words();
    let open = unfinished_name_at_end(text, heard);
    let (named, open) = heard.split_at(open.unwrap_or(heard.len()));
    let (mut words, mut names) = merge_names(text, named.to_vec(), reading.phrases);
    let open = open.first().zip(open.last());
    let open = open.map(|(first, last)| first.span.start..last.span.end);
    let cut = claimed.deferred_from();
    // The words before the cut type now, read without the rest. So a
    // reading waits when more speech may change it, or when the words
    // after the cut already do: "ts" settles "vite dot config dot".
    let typed_now = words.partition_point(|word| word.span.end <= cut);
    let read = |words: &[Word<'_>], names: &[Option<SymbolName>]| {
        glues(text, &mut words.to_vec(), &mut names.to_vec(), reading).readings
    };
    let now = read(&words[..typed_now], &names[..typed_now]);
    let whole = read(&words, &names);
    let unsettled = whole
        .iter()
        .zip(&now)
        .find(|(whole, now)| whole.waits || whole.joined != now.joined)
        .map(|(whole, _)| whole.held_from);
    if let Some(open) = &open {
        words.push(Word::plain(open.clone()));
        names.push(None);
    }
    let glues = glues(text, &mut words, &mut names, reading).glues;
    let mut names_a_symbol: Vec<bool> = names.iter().map(Option::is_some).collect();
    if open.is_some() {
        names_a_symbol.pop();
        names_a_symbol.push(true);
    }
    let cut_inside = words
        .iter()
        .zip(&names_a_symbol)
        .find(|(word, names)| **names && word.span.start < cut && cut < word.span.end)
        .map(|(word, _)| word.span.start);
    let open = open.map(|open| open.start);
    for at in cut_inside.into_iter().chain(open).chain(unsettled) {
        claimed.defer_at(at);
    }
    while let Some(at) = cut_for_edge_symbol(
        text,
        &words,
        &names,
        &names_a_symbol,
        &glues,
        claimed.deferred_from(),
    ) {
        claimed.defer_at(at);
    }
    let cut = claimed.deferred_from();
    if let Some(at) = unsettled_name_before(text, &words, &names_a_symbol, cut) {
        claimed.defer_at(at);
    }
}

/// Where a known name before `cut` starts, while more speech may still
/// change the numbers joined on to its number. Those decide whether it
/// comes apart: "P" in "P two forward slash" before "four", which types
/// `P 2/4`. A word that is no number, typed after the symbol, settles it.
fn unsettled_name_before(
    text: &str,
    words: &[Word<'_>],
    names_a_symbol: &[bool],
    cut: usize,
) -> Option<usize> {
    let names = |index: usize| names_a_symbol.get(index).is_some_and(|names| *names);
    let is_number = |word: &Word<'_>| number_in(text, word).is_some();
    let types_now = |index: usize| words.get(index).is_some_and(|word| word.span.end <= cut);
    let ends_bare = text.ends_with(char::is_alphanumeric);
    let unsettled = |index: usize| {
        let mut after = index + 1;
        while names(after) && words.get(after + 1).is_some_and(is_number) {
            after += 2;
        }
        if names(after) {
            return !types_now(after + 1);
        }
        let joined_on = after > index + 1;
        joined_on && (!types_now(after - 1) || (after == words.len() && ends_bare))
    };
    words
        .iter()
        .enumerate()
        .filter(|(_, word)| word.known_name.is_some() && word.span.start < cut)
        .find(|(index, _)| unsettled(*index))
        .map(|(_, word)| word.span.start)
}

/// Whether `text` opens on "dot", which joins digits typed before it as it
/// joins a number said before it.
pub(super) fn opens_on_a_dot(text: &str) -> bool {
    leading_name(text.split_whitespace()).is_some_and(|name| name.joins == Joins::Suffix)
}

/// Whether the word at `start` will be typed with a symbol on its left.
pub(super) fn has_joined_prefix(
    text: &str,
    reading: JoinContext<'_>,
    heard: &[Word<'_>],
    start: usize,
) -> bool {
    let (mut words, mut names) = merge_names(text, heard.to_vec(), reading.phrases);
    let glues = glues(text, &mut words, &mut names, reading).glues;
    let link = words
        .iter()
        .position(|word| word.span.start == start)
        .and_then(|at| at.checked_sub(1));
    link.is_some_and(|link| glues[link].is_some_and(Glue::joins_right))
}

/// The spans of the number words that the symbols in `heard` join as
/// digits: "three" and "five" in "three dot five", and "five" in "v2 dot
/// five".
pub(super) fn numbers_joined(
    text: &str,
    reading: JoinContext<'_>,
    heard: &[Word<'_>],
) -> Vec<Range<usize>> {
    let (mut words, mut names) = merge_names(text, heard.to_vec(), reading.phrases);
    let glues = glues(text, &mut words, &mut names, reading).glues;
    // A dot after digits typed earlier claims the number word as digits.
    let typed_as_digits = |word: &Word<'_>| {
        let as_heard = heard
            .binary_search_by_key(&word.span.start, |heard| heard.span.start)
            .map(|at| &heard[at]);
        as_heard.is_ok_and(|heard| {
            heard.span == word.span && heard.joined.is_some() && heard.joined == word.claim
        })
    };
    let mut joined = Vec::new();
    for at in 1..words.len().saturating_sub(1) {
        if glues[at].and_then(Glue::between).is_none() {
            continue;
        }
        let (left, right) = (&words[at - 1], &words[at + 1]);
        if left.joined.is_some() && right.joined.is_some() {
            joined.extend([left.span.clone(), right.span.clone()]);
        } else if typed_as_digits(right) {
            joined.push(right.span.clone());
        }
    }
    joined
}

/// Whether `text` ends on the name of a slash or backslash with no mark
/// after it, as "src forward slash" and "dot dot forward slash" do.
pub(super) fn ends_on_named_slash(text: &str) -> bool {
    let words: Vec<&str> = text.split_whitespace().collect();
    (0..words.len()).any(|index| {
        leading_name(words[index..].iter().copied()).is_some_and(|name| {
            name.word_count == words.len() - index
                && name.sentence_mark.is_none()
                && name.typed.ends_with(joins_always)
        })
    })
}

/// Which words beside it a symbol word glues to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Glue {
    /// "user underscore id" → `user_id`.
    Both(&'static str),
    /// "dot env" → `.env`.
    After(&'static str),
    /// "src forward slash" → `src/`.
    Before,
    /// "go back slash" → `go \`.
    Neither,
}

impl Glue {
    fn joins_right(self) -> bool {
        matches!(self, Self::After(_) | Self::Both(_))
    }

    fn between(self) -> Option<&'static str> {
        match self {
            Self::Both(link) => Some(link),
            Self::After(_) | Self::Before | Self::Neither => None,
        }
    }
}

struct Glued {
    /// `None` for a plain word or a symbol left a word.
    glues: Vec<Option<Glue>>,
    /// One for each dot.
    readings: Vec<Reading>,
}

/// How a dot reads. The same reading types the words and holds them, so a
/// stream types what the whole text does.
struct Reading {
    /// What the dot joins: `rs` for "dot r s". `None` when it stays a word.
    joined: Option<String>,
    /// More speech may still change `joined`: "t s" may go on to `tsx`.
    waits: bool,
    /// Where the words that wait with it start.
    held_from: usize,
}

/// How each word of `words` glues. A slash reads the word before it as
/// typed so far: "user underscore id forward slash x" → `user_id/x`, but
/// "run forward slash x" → `run /x`.
///
/// The words that say a suffix merge into one, typed in small letters:
/// "press dot R S" → `press`, `.`, `rs`.
fn glues(
    text: &str,
    words: &mut Vec<Word<'_>>,
    names: &mut Vec<Option<SymbolName>>,
    reading: JoinContext<'_>,
) -> Glued {
    let vocabulary = reading.vocabulary;
    let mut glues = Vec::with_capacity(words.len());
    let mut readings = Vec::new();
    // `goes_on` is what a symbol glued onto the next plain word: `user_`
    // before `id`. `run_from` is where the words typed so far begin.
    let mut typed_so_far = String::new();
    let mut goes_on: Option<String> = None;
    let mut run_from = 0;
    let mut index = 0;
    while index < words.len() {
        let start = words[index].span.start;
        let Some(name) = names[index] else {
            if goes_on.is_none() {
                run_from = start;
            }
            typed_so_far = goes_on.take().unwrap_or_default() + words[index].typed(text);
            glues.push(None);
            index += 1;
            continue;
        };
        let glue = match name.joins {
            Joins::Always => {
                let before = plain_word_before(text, words, names, index)
                    && (reading.writing == Writing::Prose
                        || words[index - 1].joined.is_some()
                        || reads_as_a_path(last_word(&typed_so_far), reading));
                let after = glues_to_next(text, words, names, index);
                Some(match (before, after) {
                    (true, true) => Glue::Both(name.typed),
                    (false, true) => Glue::After(name.typed),
                    (true, false) => Glue::Before,
                    (false, false) => Glue::Neither,
                })
            }
            Joins::Suffix => {
                let named = &text[run_from..words[index].span.end];
                let begins_a_listed_name = vocabulary.ends_inside_a_term(named);
                // A listed name types its own spelling, so its first
                // words wait with the dot: "cargo" in "cargo dot t".
                let held_from = match begins_a_listed_name {
                    true => run_from,
                    false => start,
                };
                let dot = dot_glue(
                    text,
                    words,
                    names,
                    index,
                    &typed_so_far,
                    reading,
                    Named {
                        begins_a_listed_name,
                        held_before: text[held_from..start].split_whitespace().count(),
                    },
                );
                let next = dot.glue.and_then(|_| words.get(index + 1));
                readings.push(Reading {
                    joined: next.map(|next| next.typed(text).to_owned()),
                    waits: dot.waits,
                    held_from,
                });
                dot.glue
            }
            Joins::Both | Joins::After => link(text, words, names, index)
                .map(Glue::Both)
                .or_else(|| opening(text, words, names, reading.place, index).map(Glue::After)),
        };
        goes_on = match glue {
            Some(Glue::Both(link)) => Some(format!("{typed_so_far}{link}")),
            Some(Glue::After(opening)) => {
                run_from = start;
                Some(opening.to_owned())
            }
            Some(Glue::Before | Glue::Neither) | None => None,
        };
        glues.push(glue);
        index += 1;
    }
    Glued { glues, readings }
}

// A dot after one of these opens a phrase of its own, so the words stay:
// "the dot com bubble", "it ends with dot rs", "only dot pdf files".
const FUNCTION_WORDS: [&str; 99] = [
    "a", "about", "after", "all", "also", "am", "an", "and", "another", "any", "are", "as", "at",
    "be", "been", "before", "between", "both", "but", "by", "can", "could", "did", "do", "does",
    "each", "every", "few", "for", "from", "had", "has", "have", "he", "her", "him", "his", "i",
    "if", "in", "into", "is", "it", "its", "just", "like", "many", "may", "me", "might", "more",
    "most", "must", "my", "no", "nor", "not", "of", "on", "only", "or", "other", "our", "over",
    "per", "several", "she", "should", "so", "some", "such", "than", "that", "the", "their",
    "them", "then", "these", "they", "this", "those", "to", "under", "us", "via", "was", "we",
    "were", "what", "when", "where", "which", "whose", "will", "with", "without", "would", "you",
    "your",
];

fn is_function_word(typed: &str) -> bool {
    let word = typed
        .trim_start_matches(|c: char| c.is_ascii_punctuation())
        .to_lowercase();
    FUNCTION_WORDS.contains(&word.as_str())
}

/// The words before a dot, as the name they may begin.
#[derive(Clone, Copy)]
struct Named {
    /// They and the dot begin a listed name.
    begins_a_listed_name: bool,
    /// How many of them a stream holds with the dot.
    held_before: usize,
}

struct DotGlue {
    glue: Option<Glue>,
    /// More speech may still change how the dot glues.
    waits: bool,
}

/// How "dot" at `index` glues. It joins two numbers, "two dot five" →
/// `2.5`, or a word and the suffix said after it, "press dot rs" →
/// `press.rs`, through any parts between: "vite dot config dot ts".
/// Opening the dictation it joins a suffix or a dot name: "dot env" →
/// `.env`. Anywhere else it is a word: "a red dot appeared".
///
/// A listed name outranks those rules: `about.html` joins after its
/// function word, and `main.go` at its everyday suffix.
///
/// `typed_before` is the text typed up to the dot, and `named` reads its
/// words as a name. The words that say a joined suffix merge into one.
fn dot_glue(
    text: &str,
    words: &mut Vec<Word<'_>>,
    names: &mut Vec<Option<SymbolName>>,
    index: usize,
    typed_before: &str,
    reading: JoinContext<'_>,
    named: Named,
) -> DotGlue {
    let settled = |glue| DotGlue { glue, waits: false };
    let Some(dot) = names[index].map(|name| name.typed) else {
        return settled(None);
    };
    let stem = last_word(typed_before);
    let after_a_word = index > 0
        && plain_word_before(text, words, names, index)
        && joins_after(text, words, index - 1);
    let joins_the_next = after_a_word && joins_a_pair(text, words, index);
    let digit = |c: char| c.is_ascii_digit();
    // A number said in several words pairs with digits typed earlier
    // through its joined form: `-20`, "dot one two" → `-20.12`.
    let joins_typed_digits = after_a_word
        && stem.ends_with(digit)
        && words.get(index + 1).is_some_and(|after| {
            after.joined.is_some() && names[index + 1].is_none() && !line_break(text, words, index)
        });
    if joins_the_next || joins_typed_digits {
        let (before, after) = (&words[index - 1], &words[index + 1]);
        let number_before = before.joined.is_some() || stem.ends_with(digit);
        let number_after = after.joined.is_some() || after.typed(text).starts_with(digit);
        if number_before && number_after {
            // Digits typed earlier have no joined form to pair with, so the
            // number after them types its own: `v2`, "dot five" → `v2.5`.
            if before.joined.is_none() && after.joined.is_some() && after.claim != after.joined {
                words[index + 1].claim = after.joined.clone();
            }
            return settled(Some(Glue::Both(dot)));
        }
    }
    // After a function word the dot opens a phrase of its own, and a count
    // before a suffix is plain talk: "three dot md files". A number inside
    // a name is no count: "part underscore 2 dot rs". Nor is one that
    // holds a dot: `2026.11`, "dot csv".
    let counts = |word: &Word<'_>| {
        let whole_number = |number: &str| number.chars().all(digit);
        stem == word.typed(text) && word.joined.as_deref().is_some_and(whole_number)
    };
    let names_a_file = after_a_word
        && !is_function_word(stem)
        && !stem.chars().all(digit)
        && !index
            .checked_sub(1)
            .is_some_and(|before| counts(&words[before]));
    let vocabulary = reading.vocabulary;
    let after = after_a_dot(
        text,
        words,
        names,
        index,
        stem,
        vocabulary,
        Wait {
            parts_left: MAX_INNER_PARTS,
            held_before: named.held_before,
        },
    );
    let opens_the_dictation = index == 0 && reading.place == Place::Start;
    let waits = after.waits
        && (names_a_file || opens_the_dictation || (after_a_word && named.begins_a_listed_name));
    let joins = joins_the_next && (names_a_file || after.listed);
    let glue = match &after.said {
        Some(_) if opens_the_dictation => Glue::After(dot),
        Some(said) if said.ends_a_name && joins => Glue::Both(dot),
        _ => {
            let glue = (joins && after.reaches_a_suffix).then_some(Glue::Both(dot));
            return DotGlue { glue, waits };
        }
    };
    if let Some(said) = after.said {
        merge_words(words, names, index + 1, said.words);
    }
    DotGlue {
        glue: Some(glue),
        waits,
    }
}

struct SaidAfterADot {
    /// A suffix or dot name types in small letters, with the marks after
    /// it: "HTML." → `html.`.
    words: Merged,
    /// `rs` after a name, rather than a dot name that only opens one, as
    /// `env`.
    ends_a_name: bool,
    /// It ends a name the vocabulary lists: `go` after `main`.
    listed: bool,
}

/// What the words after a dot make of it.
struct AfterADot {
    /// The name the dot joins is one the vocabulary lists.
    listed: bool,
    /// The suffix or dot name said right after the dot.
    said: Option<SaidAfterADot>,
    /// The next word is a part of the name, and a later dot ends the name
    /// in a suffix: "config" in "vite dot config dot ts".
    reaches_a_suffix: bool,
    /// More speech may still change the two above: "t s" may go on to
    /// `tsx`, and "config" may reach a suffix.
    waits: bool,
    /// The last word a stream waits on before the two above are settled.
    waited_through: usize,
}

/// How far a dot's reading may go on.
#[derive(Clone, Copy)]
struct Wait {
    /// The parts the name may still hold before its suffix.
    parts_left: usize,
    /// The words before the dot that a stream holds with it.
    held_before: usize,
}

/// The most parts between a name's first word and its suffix.
/// `app.spec.config.ts` has two: `spec` and `config`.
const MAX_INNER_PARTS: usize = 3;

/// What the words after the dot at `index` make of it. They may say a
/// suffix or a dot name: "rs", or letters one by one, as "r s". The
/// longest suffix the letters spell wins: "t s x" → `tsx`. Letters that
/// are each a word spell nothing: "a I" in "the red dot a I mean". Or the
/// next word is a part of the name, one of `wait.parts_left` at most.
///
/// `typed_before` is the word typed up to the dot. After a site name a
/// country ends the name, `example.co` → `uk`, and after a name that
/// opens on a dot a dot name does, `.env` → `local`. So does the rest of
/// a name the recognizer wrote through its suffix: `example.com` after
/// "www dot".
///
/// A stream holds the words from the dot on until they are settled, and
/// holds at most [`MAX_DEFERRED_WORDS`]. The word before the dot is among them
/// when its form may change, and so are the `wait.held_before` first
/// words of a listed name, which its spelling may retype. A name that
/// needs a longer wait leaves the dot a word, whole or streamed.
fn after_a_dot(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
    typed_before: &str,
    vocabulary: &VocabularyMatcher,
    wait: Wait,
) -> AfterADot {
    let read = |said: Option<SaidAfterADot>, waits, waited_through| AfterADot {
        listed: said.as_ref().is_some_and(|said| said.listed),
        said,
        reaches_a_suffix: false,
        waits,
        waited_through,
    };
    let last = words.len() - 1;
    let holds = |through: usize| {
        let held = &text[words[index].span.start..words[through].span.end];
        // The bound already leaves room for the word before the dot.
        held.split_whitespace().take(MAX_DEFERRED_WORDS).count()
            + wait.held_before.saturating_sub(1)
            < MAX_DEFERRED_WORDS
    };
    if index == last {
        return read(None, true, index);
    }
    if names[index + 1].is_some() || line_break(text, words, index) {
        return read(None, false, index);
    }
    let said = said_in_a_word(text, &words[index + 1], typed_before, vocabulary);
    let ends_a_name = said.as_ref().is_some_and(|said| said.ends_a_name);
    // A letter that ends a listed name gives way only to a longer listed
    // name: `main.cpp` outranks `main.c`, which outranks an unlisted
    // `main.csv`.
    let ends_a_listed_name = said.as_ref().is_some_and(|said| said.listed);
    let letters = letters_from(text, words, names, index + 1);
    let run: String = letters.iter().map(|said| said.letter).collect();
    let name = |count: usize| {
        let stem = typed_before.trim_start_matches(OPENING_MARKS);
        format!("{stem}.{}", &run[..count])
    };
    let waited = (1..=run.len())
        .take_while(|&count| {
            (!ends_a_listed_name && begins_a_longer_suffix(&run[..count]))
                || vocabulary.begins_a_written_name(&name(count))
        })
        .count();
    let spelled = (MIN_SPELLED_SUFFIX..=letters.len())
        .rev()
        .find_map(|count| {
            let listed = vocabulary.spelling_of_name(&name(count)).is_some();
            let spells = !ends_a_listed_name
                && is_suffix(&run[..count])
                && !is_spelled_by_one_letter_words(&run[..count]);
            (listed || spells).then_some((count, listed))
        })
        .filter(|_| holds(index + waited))
        .map(|(count, listed)| SaidAfterADot {
            ends_a_name: true,
            listed,
            words: Merged {
                word_count: count,
                typed: run[..count].to_owned() + letters[count - 1].marks,
            },
        });
    let ends_the_text =
        index + letters.len() == last && letters.last().is_some_and(|said| said.marks.is_empty());
    let may_go_on = ends_the_text && waited == letters.len() && holds(last);
    if spelled.is_some() || may_go_on {
        let said = spelled.or(said.filter(|_| ends_a_name));
        return read(said, may_go_on, index + waited);
    }
    if ends_a_name {
        return read(said, false, index);
    }
    let part = index + 1;
    if wait.parts_left == 0
        || !is_inner_part(text, words, names, part)
        || (part < last && !is_dot(names, part + 1))
    {
        // The vocabulary reads first: "about dot html" can become the
        // single word `about.html` after this dot, though "about" alone
        // cannot be an inner part.
        let heard = &text[words[part].span.start..words[last].span.end];
        let waits = holds(last) && !heard.contains('\n') && vocabulary.ends_inside_a_term(heard);
        return read(said, waits, if waits { last } else { index });
    }
    if part == last {
        return read(said, holds(last), last);
    }
    let typed = format!("{typed_before}.{}", words[part].typed(text));
    let rest = after_a_dot(
        text,
        words,
        names,
        part + 1,
        &typed,
        vocabulary,
        Wait {
            parts_left: wait.parts_left - 1,
            ..wait
        },
    );
    let ends =
        rest.said.is_some_and(|said| said.ends_a_name) && joins_a_pair(text, words, part + 1);
    let reaches_a_suffix = (ends || rest.reaches_a_suffix) && holds(rest.waited_through);
    AfterADot {
        listed: reaches_a_suffix && rest.listed,
        said,
        reaches_a_suffix,
        waits: rest.waits && holds(last),
        waited_through: rest.waited_through,
    }
}

/// The suffix or dot name `next` says after a dot, or the rest of a name
/// it goes on through.
fn said_in_a_word(
    text: &str,
    next: &Word<'_>,
    typed_before: &str,
    vocabulary: &VocabularyMatcher,
) -> Option<SaidAfterADot> {
    let (word, marks) = split_marks(next.typed(text));
    let lowered = word.to_lowercase();
    let stem = typed_before.trim_start_matches(OPENING_MARKS);
    let listed = vocabulary
        .spelling_of_name(&format!("{stem}.{lowered}"))
        .is_some();
    let ends_a_name = listed
        || is_suffix(&lowered)
        || is_country_after(typed_before, &lowered)
        || (typed_before.starts_with('.') && is_dot_name(&lowered));
    if ends_a_name || is_dot_name(&lowered) {
        // A word an earlier step typed keeps the spelling it was given.
        let spelled = match next.claim {
            Some(_) => word,
            None => &lowered,
        };
        return Some(SaidAfterADot {
            ends_a_name,
            listed,
            words: Merged {
                word_count: 1,
                typed: format!("{spelled}{marks}"),
            },
        });
    }
    ends_in_a_written_suffix(typed_before, word).then(|| SaidAfterADot {
        ends_a_name: true,
        listed: false,
        words: Merged {
            word_count: 1,
            typed: next.typed(text).to_owned(),
        },
    })
}

/// Whether `word`, said after a dot, goes on through a suffix the
/// recognizer wrote: `tar.gz`, or `co.uk` after `typed_before`.
fn ends_in_a_written_suffix(typed_before: &str, word: &str) -> bool {
    word.rsplit_once('.').is_some_and(|(parts, suffix)| {
        let suffix = suffix.to_lowercase();
        is_joinable(word)
            && (is_suffix(&suffix) || is_country_after(&format!("{typed_before}.{parts}"), &suffix))
    })
}

fn is_dot(names: &[Option<SymbolName>], index: usize) -> bool {
    names
        .get(index)
        .copied()
        .flatten()
        .is_some_and(|name| name.joins == Joins::Suffix)
}

/// Whether the word at `index`, after a dot, may sit inside a name: a
/// plain word on the dot's line, with no mark beside it.
fn is_inner_part(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
) -> bool {
    let Some(word) = words.get(index) else {
        return false;
    };
    let typed = word.typed(text);
    names[index].is_none()
        && word.joined.is_none()
        && is_joinable(typed)
        && !typed.contains(' ')
        && !is_function_word(typed)
        && !typed.chars().all(|c| c.is_ascii_digit())
        && !line_break(text, words, index - 1)
        && (index + 1 == words.len() || !line_break(text, words, index))
}

struct Merged {
    word_count: usize,
    typed: String,
}

/// A letter said on its own, in small letters, and the marks after it.
struct SaidLetter<'t> {
    letter: char,
    marks: &'t str,
}

/// The letters said one by one from `first` on: "r s" → `r`, `s`. A mark,
/// a line break, or a claimed word ends them.
fn letters_from<'t>(
    text: &'t str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    first: usize,
) -> Vec<SaidLetter<'t>> {
    let mut letters = Vec::new();
    for index in first..words.len() {
        let word = &words[index];
        if word.claim.is_some() || names[index].is_some() || line_break(text, words, index - 1) {
            break;
        }
        let (said, marks) = split_marks(&text[word.span.clone()]);
        let mut said = said.chars();
        let Some(letter) = said.next().filter(char::is_ascii_alphabetic) else {
            break;
        };
        if said.next().is_some() {
            break;
        }
        letters.push(SaidLetter {
            letter: letter.to_ascii_lowercase(),
            marks,
        });
        if !marks.is_empty() {
            break;
        }
    }
    letters
}

/// `word` and the marks after it: `rs` and `.` of "rs.".
fn split_marks(word: &str) -> (&str, &str) {
    let bare = word.trim_end_matches(|c: char| c.is_ascii_punctuation());
    word.split_at(bare.len())
}

fn merge_words(
    words: &mut Vec<Word<'_>>,
    names: &mut Vec<Option<SymbolName>>,
    first: usize,
    merged: Merged,
) {
    let last = first + merged.word_count - 1;
    let span = words[first].span.start..words[last].span.end;
    words.splice(
        first..=last,
        [Word::claimed(span, Cow::Owned(merged.typed))],
    );
    names.drain(first + 1..=last);
}

/// Whether the symbol at `index` glues to the next plain word, with no
/// line break or mark between.
fn glues_to_next(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
) -> bool {
    index + 1 < words.len()
        && names[index + 1].is_none()
        && names[index].is_some_and(|name| name.sentence_mark.is_none())
        && !line_break(text, words, index)
        && !words[index + 1]
            .typed(text)
            .starts_with(|c: char| c.is_ascii_punctuation())
}

/// Whether a plain word ends right before `index`, with no line break or
/// mark between.
fn plain_word_before(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
) -> bool {
    index > 0
        && names[index - 1].is_none()
        && !line_break(text, words, index - 1)
        && !words[index - 1]
            .typed(text)
            .ends_with(|c: char| c.is_ascii_punctuation())
}

/// The last word of `typed`, all a later segment sees of it: "Bucket" of
/// `S3 Bucket`.
fn last_word(typed: &str) -> &str {
    typed.split_whitespace().next_back().unwrap_or_default()
}

/// Whether a slash after `typed` glues to it: `src/`, `.local/`, but
/// `run /`. An English word glues only as a project path: `build-tools/`.
fn reads_as_a_path(typed: &str, reading: JoinContext<'_>) -> bool {
    // Only the typed text counts, so a later segment that sees only it
    // decides the same.
    let word = typed.trim_start_matches(OPENING_MARKS).replace('’', "'");
    let letter = |c: char| c.is_alphabetic() || matches!(c, '\'' | '-');
    reading.vocabulary.names_a_path(&word)
        || !word.chars().all(letter)
        || !is_english(&word.to_lowercase())
}

/// What a name types: "forward slash." → `/.`.
fn typed(name: Option<SymbolName>) -> String {
    let Some(name) = name else {
        return String::new();
    };
    let mut typed = name.typed.to_owned();
    typed.extend(name.sentence_mark);
    typed
}

/// What the symbol at `index` types when it joins only the next word:
/// "hyphen hyphen amend" → `--amend`, or "dot env" → `.env` at the start.
fn opening(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    place: Place,
    index: usize,
) -> Option<&'static str> {
    let name = names[index]?;
    let opens = name.joins == Joins::After || (index == 0 && place == Place::Start);
    let next = words.get(index + 1)?;
    let joins = !line_break(text, words, index) && joinable_after_a_symbol(next.typed(text));
    (opens && joins && name.sentence_mark.is_none()).then_some(name.typed)
}

/// Whether `index` names a run like `../` with no word after it to join:
/// "cd dot dot forward slash" → `cd ../`.
fn prefix_run_alone(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
) -> bool {
    let Some(name) = names[index].filter(|name| name.joins == Joins::After) else {
        return false;
    };
    let nothing_after =
        index + 1 == words.len() || line_break(text, words, index) || name.sentence_mark.is_some();
    nothing_after && name.typed.ends_with(joins_always)
}

/// Merges each name said in several words, as "back slash", into one
/// word, and returns each word's name.
///
/// A name inside a dictionary phrase the text says whole names no symbol:
/// "dot" in "red dot go", with that phrase listed.
fn merge_names<'a>(
    text: &str,
    words: Vec<Word<'a>>,
    phrases: &[Range<usize>],
) -> (Vec<Word<'a>>, Vec<Option<SymbolName>>) {
    let mut whole: Vec<Word<'a>> = Vec::with_capacity(words.len());
    let mut names = Vec::with_capacity(words.len());
    let mut index = 0;
    while index < words.len() {
        let name = leading_name(unclaimed_words_from(text, &words, index));
        let last = index + name.map_or(1, |name| name.word_count) - 1;
        let named = words[index].span.start..words[last].span.end;
        let covers = |said: &Range<usize>| said.start <= named.start && named.end <= said.end;
        let listed_as_a_word = phrases.iter().any(covers);
        match name.filter(|_| !listed_as_a_word) {
            Some(name) => {
                whole.push(Word::plain(named));
                names.push(Some(name));
            }
            None => {
                whole.extend(words[index..=last].iter().cloned());
                names.extend((index..=last).map(|_| None));
            }
        }
        index = last + 1;
    }
    (whole, names)
}

/// The words from `index` that may say a name together: unclaimed, with no
/// joined form, and on one line.
fn unclaimed_words_from<'s>(
    text: &'s str,
    words: &'s [Word<'_>],
    index: usize,
) -> impl Iterator<Item = &'s str> + Clone {
    words[index..]
        .iter()
        .enumerate()
        .take_while(move |(offset, word)| {
            word.claim.is_none()
                && word.joined.is_none()
                && (*offset == 0 || !line_break(text, words, index + offset - 1))
        })
        .map(move |(_, word)| word.typed(text))
}

/// Where a name the text ends on starts, while more words may change it:
/// at "back" in "cd back".
fn unfinished_name_at_end(text: &str, words: &[Word<'_>]) -> Option<usize> {
    let mut first = 0;
    while first < words.len() {
        let said = unclaimed_words_from(text, words, first);
        let left = words.len() - first;
        let named = leading_name(said.clone()).map_or(0, |name| name.word_count);
        let open = (named < left && opens_a_name(said.clone())) || opens_a_join_after(said.clone());
        if open && said.count() == left {
            return Some(first);
        }
        first += named.max(1);
    }
    None
}

/// Where the cut moves for the symbol word beside it, `None` if it stays:
/// at "underscore" in "user underscore". A symbol that joins always moves
/// it even after a word it won't glue to: "go forward slash".
fn cut_for_edge_symbol(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    names_a_symbol: &[bool],
    glues: &[Option<Glue>],
    deferred_from: usize,
) -> Option<usize> {
    let first = words.partition_point(|word| word.span.start < deferred_from);
    let at_cut = names_a_symbol.get(first).is_some_and(|names| *names);
    let index = if at_cut { first } else { first.checked_sub(1)? };
    if !names_a_symbol[index] {
        return None;
    }
    // When the word after the symbol is held, the symbol goes with it if
    // it joins that word: the dashes in `dot --help` do, the first dot in
    // "two dot test dot sqlite" doesn't.
    if !at_cut && let Some(right) = words.get(first) {
        if glues[index].is_some_and(Glue::joins_right) {
            return Some(words[index].span.start);
        }
        // Held words that may still type a built-in word may join as one:
        // "four" in "movie dot four" goes on as `4K`, a part of the name.
        if right.claim.is_none() && built_in::may_open_with_a_word(&text[right.span.start..]) {
            return Some(words[index].span.start);
        }
        // A held "one one" can't join as words, but one more digit types
        // it as `112`, which joins. So the symbol may still wait with it.
        if joinable_after_a_symbol(right.typed(text))
            || !right.joined.as_deref().is_some_and(joinable_after_a_symbol)
        {
            return None;
        }
    }
    let Some(left) = index.checked_sub(1) else {
        return (!at_cut).then(|| words[index].span.start);
    };
    let always = names[index].is_some_and(|name| name.joins == Joins::Always);
    let joins = match always {
        true => matches!(glues[index], Some(Glue::Both(_) | Glue::Before)),
        false => joins_after(text, words, left),
    };
    // An English word before a slash, as `run` in `run /`, types now. The
    // next text reads it the same way.
    let reads_apart = always && plain_word_before(text, words, names, index);
    // A dot joins digits typed before it, so a number already typed in
    // digits types now: `2026` before "dot". So does a number word joined
    // to the word before it, once the word after the dot is no number:
    // "two" in "service hyphen two dot api". Alone it is a count, which a
    // dot reads only while it is heard.
    let types_now = |word: &Word<'_>| {
        let before_a_word = words
            .get(index + 1)
            .is_some_and(|next| next.joined.is_none() && !names_a_symbol[index + 1]);
        let in_a_name = left
            .checked_sub(1)
            .is_some_and(|link| glues[link].is_some_and(Glue::joins_right));
        names[index].is_some_and(|name| name.joins == Joins::Suffix)
            && (word.joined.as_deref() == Some(word.typed(text)) || (before_a_word && in_a_name))
    };
    let defers_left = match joins {
        false => at_cut && !reads_apart,
        true => words[left].joined.is_some() && !types_now(&words[left]),
    };
    if defers_left {
        return Some(words[left].span.start);
    }
    ((joins || always) && !at_cut).then(|| words[index].span.start)
}

/// What the symbol at `index` types between two joinable words on one
/// line: `_` in "user underscore id".
fn link(
    text: &str,
    words: &[Word<'_>],
    names: &[Option<SymbolName>],
    index: usize,
) -> Option<&'static str> {
    let symbol = names[index]
        .filter(|name| name.joins == Joins::Both)
        .map(|name| name.typed)?;
    joins_a_pair(text, words, index).then_some(symbol)
}

/// Whether the words beside `index` can join through it: both joinable,
/// on its line.
fn joins_a_pair(text: &str, words: &[Word<'_>], index: usize) -> bool {
    let beside = index
        .checked_sub(1)
        .and_then(|left| words.get(left))
        .zip(words.get(index + 1));
    let Some((left, right)) = beside else {
        return false;
    };
    let joined = left.joined.is_some() && right.joined.is_some();
    let form = |word| {
        if joined {
            in_join(text, word)
        } else {
            word.typed(text)
        }
    };
    let breaks = line_break(text, words, index - 1) || line_break(text, words, index);
    !breaks && joinable_before_a_symbol(form(left)) && joinable_after_a_symbol(form(right))
}

/// Whether the word at `left` may join through the symbol word after it,
/// whatever comes next: no line break between them, and the word can sit
/// in a join.
fn joins_after(text: &str, words: &[Word<'_>], left: usize) -> bool {
    !line_break(text, words, left) && joinable_before_a_symbol(in_join(text, &words[left]))
}

/// Whether a line break separates the word at `index` from the next.
fn line_break(text: &str, words: &[Word<'_>], index: usize) -> bool {
    text[words[index].span.end..words[index + 1].span.start].contains('\n')
}

/// What `word` types in a join beside another word with a joined form:
/// "one four" types `14`.
fn in_join<'s>(text: &'s str, word: &'s Word<'_>) -> &'s str {
    word.joined.as_deref().unwrap_or_else(|| word.typed(text))
}

/// The number `word` gives a join on to a known name's number: its joined
/// form, or the digits it was typed in. A mark that closes the text after
/// it is no part of it: `5)`.
fn number_in<'s>(text: &'s str, word: &'s Word<'_>) -> Option<&'s str> {
    let number = word.joined.as_deref().unwrap_or_else(|| word.typed(text));
    let number = split_marks(number).0;
    let digits = !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit());
    (word.joined.is_some() || digits).then_some(number)
}

/// What a known name types before the numbers a spoken symbol joins on to
/// its number.
enum NameBefore {
    /// They make a version of it: `v2` before `.5`.
    Stays(String),
    /// They make none: `P 2` before `/4`.
    ComesApart(String),
}

/// Whether `word` can sit before a symbol in a join, punctuation before it
/// aside.
fn joinable_before_a_symbol(word: &str) -> bool {
    is_joinable(word.trim_start_matches(|c: char| c.is_ascii_punctuation()))
}

/// Whether `word` can sit after a symbol in a join, punctuation after it
/// aside.
fn joinable_after_a_symbol(word: &str) -> bool {
    is_joinable(word.trim_end_matches(|c: char| c.is_ascii_punctuation()))
}

fn is_joinable(word: &str) -> bool {
    word.starts_with(char::is_alphanumeric)
        && word.ends_with(char::is_alphanumeric)
        && word.chars().all(|c| c.is_alphanumeric() || is_symbol(c))
        && !is_one_word_name(word)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::super::{Attachment, Language};
    use super::super::correction::Preceding;
    use super::super::corrector::tests::{listing, streamed};
    use super::super::vocabulary::PersonalRules;
    use super::super::{JoinSymbols, Layer, VocabularyMatcher, Writing};
    use crate::cancel::CancelToken;

    fn applied(heard: &str) -> String {
        let mut text = heard.to_owned();
        JoinSymbols.apply(&mut text, &CancelToken::never()).unwrap();
        text
    }

    #[rstest]
    #[case("dot about", "dot html now", ".about.html now")]
    #[case(
        "visit example dot about",
        "dot html now",
        "visit example.about.html now"
    )]
    #[case("dot about", "the topic now", "dot about the topic now")]
    fn a_dot_waits_for_the_name_after_it(
        #[case] before: &str,
        #[case] after: &str,
        #[case] expected: &str,
    ) {
        let vocabulary = VocabularyMatcher::new(["about.html"]).unwrap();
        assert_eq!(
            streamed(
                &[(before, None), (after, None)],
                &vocabulary,
                Writing::Commands
            ),
            expected
        );
    }

    #[rstest]
    #[case::underscore_between_words("user underscore id", "user_id")]
    #[case::underscore_chain("max underscore retry underscore count", "max_retry_count")]
    #[case::hyphen_between_words("user hyphen id", "user-id")]
    #[case::dot_before_a_suffix("open press dot rs", "open press.rs")]
    #[case::dot_in_a_site_name("go to example dot com", "go to example.com")]
    #[case::suffix_in_capitals("open index dot HTML", "open index.html")]
    #[case::suffix_before_a_mark("open press dot rs.", "open press.rs.")]
    #[case::suffix_after_a_suffix("archive dot tar dot gz", "archive.tar.gz")]
    #[case::suffix_said_letter_by_letter("open press dot r s", "open press.rs")]
    #[case::suffix_letters_in_capitals("open press dot R S now", "open press.rs now")]
    #[case::longest_suffix_the_letters_spell("open app dot t s x", "open app.tsx")]
    #[case::letters_past_the_suffix("press dot r s a lot", "press.rs a lot")]
    #[case::suffix_letters_before_a_mark("open press dot r s, then", "open press.rs, then")]
    #[case::written_name_after_a_dot("go to www dot example.com", "go to www.example.com")]
    #[case::written_suffixes_after_a_dot("unpack archive dot tar.gz", "unpack archive.tar.gz")]
    #[case::written_country_after_a_dot("visit bbc dot co.uk", "visit bbc.co.uk")]
    #[case::name_too_long_to_hold(
        "open app dot config dot g r a p h q l",
        "open app dot config.graphql"
    )]
    #[case::name_with_parts_before_its_suffix("open vite dot config dot ts", "open vite.config.ts")]
    #[case::site_with_a_host("go to www dot example dot com", "go to www.example.com")]
    #[case::site_in_a_country("visit example dot co dot uk", "visit example.co.uk")]
    #[case::site_in_a_country_after_a_part("visit oxford dot ac dot uk", "visit oxford.ac.uk")]
    #[case::three_dots("wait dot dot dot okay", "wait...okay")]
    #[case::three_dots_listed_with_commas("wait dot, dot, dot okay", "wait...okay")]
    #[case::two_dots("zero dot dot ten", "zero..ten")]
    #[case::joined_word_as_neighbor("aria-kit dot rs", "aria-kit.rs")]
    #[case::keeps_each_words_casing("User Underscore ID", "User_ID")]
    #[case::symbol_word_in_capitals("user UNDERSCORE id", "user_id")]
    #[case::brackets_around_the_join("(user underscore id)", "(user_id)")]
    #[case::extra_spaces_around_the_symbol("user   underscore  id", "user_id")]
    #[case::spacing_elsewhere_is_kept("say  user underscore id  now", "say  user_id  now")]
    #[case::non_ascii_word("café underscore menu", "café_menu")]
    #[case::slash_between_words("src forward slash main", "src/main")]
    #[case::backslash_between_words("c backslash windows", "c\\windows")]
    #[case::backslash_said_apart("c Back  Slash windows", "c\\windows")]
    #[case::repeated_symbol("x underscore underscore init", "x__init")]
    #[case::repeated_name_said_apart("c back slash back slash server", "c\\\\server")]
    #[case::repeated_name_said_both_ways("c backslash back slash server", "c\\\\server")]
    #[case::listed_with_commas("c forward slash, forward slash, server", "c//server")]
    #[case::joined_slash_as_neighbor("src/main forward slash lib", "src/main/lib")]
    #[case::small_word_neighbor("to underscore string", "to_string")]
    #[case::flag_after_a_word("git commit hyphen hyphen amend", "git commit --amend")]
    #[case::flag_after_a_comma("then, hyphen hyphen verbose", "then, --verbose")]
    #[case::flag_first("hyphen hyphen verbose", "--verbose")]
    #[case::path_from_here("run dot forward slash build", "run ./build")]
    #[case::path_from_the_parent(
        "cd dot dot forward slash src forward slash main",
        "cd ../src/main"
    )]
    #[case::join_before_a_flag("user underscore id hyphen hyphen all", "user_id --all")]
    // Accepted risk: a symbol word in ordinary prose still joins.
    #[case::symbol_word_in_prose("add a hyphen here", "add a-here")]
    fn joins(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(applied(heard), typed);
    }

    #[rstest]
    #[case::empty("")]
    #[case::symbol_word_first("dot com")]
    #[case::symbol_word_last("user underscore")]
    #[case::dash_is_a_word("aria dash kit dash test")]
    #[case::point_is_a_word("about 2 point 5 seconds")]
    #[case::comma_before_symbol("user, underscore id")]
    #[case::comma_after_symbol("user underscore, id")]
    #[case::bracket_before_right_word("user underscore (id)")]
    #[case::apostrophe_in_word("user's underscore id")]
    #[case::symbol_inside_longer_word("hyphenated underscored dotted")]
    #[case::line_break_between_words("user\nunderscore id")]
    #[case::line_break_inside_a_name("c back\nslash windows")]
    #[case::unlisted_symbols_in_a_row("x underscore dot y")]
    #[case::slash_between_words_of_prose("read and slash or write")]
    #[case::comma_inside_a_name("Come back, slash the price")]
    #[case::flag_said_last("go hyphen hyphen")]
    #[case::dot_between_plain_words("set user dot name first")]
    #[case::dot_before_a_folder_name("open docs dot local")]
    #[case::dot_before_an_everyday_word("watch the red dot go dark")]
    #[case::dot_as_a_noun("a red dot appeared on screen")]
    #[case::dot_naming_a_product("the dot product of two vectors")]
    #[case::dot_after_an_adjective("a polka dot dress")]
    #[case::dot_said_last("the line ends with a dot")]
    #[case::suffix_after_an_article("add a dot rs file")]
    #[case::site_suffix_after_an_article("the dot com bubble burst")]
    #[case::dot_name_after_an_article("open the dot env file")]
    #[case::suffix_after_a_preposition("it ends with dot rs")]
    #[case::suffix_after_an_adverb("only dot pdf files are allowed")]
    #[case::suffix_after_digits("open 21 dot txt")]
    #[case::suffix_after_a_comma("then, dot rs")]
    #[case::dot_name_after_a_word("open dot env")]
    #[case::two_dots_listed_with_a_comma("connect the dot, dot the i")]
    #[case::one_letter_of_a_suffix("open press dot r")]
    #[case::letters_that_spell_no_suffix("open press dot q z")]
    #[case::letter_after_an_abbreviation("at nine p.m s")]
    #[case::letter_after_a_written_word("open press.rs a")]
    #[case::letter_after_a_written_suffix("open main.js x")]
    #[case::letter_word_after_a_written_letter("I built libmath.a I think")]
    #[case::letter_after_a_written_suffix_of_one_letter("compile the sqlite3.c C source file")]
    #[case::letter_after_a_written_script("Rscript analysis.R S")]
    #[case::letters_after_a_name_nothing_lists("open http_client.r s")]
    #[case::written_abbreviation_after_a_dot("a polka dot e.g. this")]
    #[case::letters_after_a_written_everyday_suffix("open main.go v now")]
    #[case::letter_word_after_written_initials("the U.S.A I think")]
    #[case::letter_words_after_a_dot("the red dot a I mean the blue one")]
    #[case::verb_after_a_dot("watch the red dot zip across the screen")]
    #[case::parts_that_reach_no_suffix("email first dot last now")]
    #[case::country_after_a_plain_word("it works dot uk")]
    #[case::mark_between_suffix_letters("open press dot r, s")]
    #[case::line_break_before_the_suffix("open press dot\nrs")]
    #[case::line_break_after_a_flag("hyphen hyphen\nverbose")]
    fn leaves_unchanged(#[case] heard: &str) {
        assert_eq!(applied(heard), heard);
    }

    #[rstest]
    #[case::name_said_last("src forward slash", "src/")]
    #[case::name_said_alone("forward slash", "/")]
    #[case::name_opening_later_text("forward slash conf", "/conf")]
    #[case::name_said_apart_last("cd back slash", "cd\\")]
    #[case::comma_after_the_name("c back slash, windows", "c\\windows")]
    #[case::comma_before_the_name("path, forward slash usr", "path, /usr")]
    #[case::line_break_before_the_name("src\nforward slash main", "src\n/main")]
    #[case::sentence_ending_on_the_name("src forward slash.", "src/.")]
    #[case::repeated_name("forward slash forward slash host", "//host")]
    #[case::after_another_symbols_name("x underscore forward slash y", "x underscore /y")]
    #[case::run_said_last("cd dot dot forward slash", "cd ../")]
    #[case::run_alone("dot forward slash", "./")]
    #[case::run_ending_a_sentence("type dot forward slash? Okay", "type ./? Okay")]
    #[case::run_ending_a_sentence_before_a_word(
        "type dot forward slash? run forward slash help",
        "type ./? run /help"
    )]
    #[case::run_before_a_line_break("cd dot dot forward slash\nls", "cd ../\nls")]
    fn a_named_slash_always_types(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(applied(heard), typed);
    }

    #[rstest]
    #[case::after_a_command("run forward slash review", "run /review")]
    #[case::said_last("go back slash", "go \\")]
    #[case::in_a_path_from_the_root("forward slash users forward slash x", "/users/x")]
    #[case::in_a_path_from_the_parent(
        "cd dot dot forward slash crates forward slash aria",
        "cd ../crates/aria"
    )]
    #[case::after_a_spoken_compound("build hyphen tools forward slash main", "build-tools /main")]
    #[case::after_a_spoken_compound_of_a_path("user underscore id forward slash x", "user_id/x")]
    #[case::after_a_number("24 forward slash 7", "24/7")]
    #[case::after_a_contraction("let's forward slash review", "let's /review")]
    #[case::after_a_hyphenated_word("re-run forward slash test", "re-run /test")]
    #[case::after_a_typographic_apostrophe("it’s forward slash x", "it’s /x")]
    fn a_named_slash_stands_apart_unless_the_word_before_reads_as_a_path(
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        assert_eq!(applied(heard), typed);
    }

    #[rstest]
    #[case::pair_of_words("read and forward slash or write", "read and/or write")]
    #[case::after_a_comma("done, forward slash review", "done, /review")]
    #[case::after_a_line_break("done\nforward slash review", "done\n/review")]
    #[case::opening_the_dictation("forward slash review", "/review")]
    fn a_named_slash_joins_a_plain_word_in_prose(#[case] heard: &str, #[case] typed: &str) {
        let corrected = VocabularyMatcher::default().correct_spoken(heard, Writing::Prose);
        assert_eq!(
            corrected.map(|corrected| corrected.text).as_deref(),
            Some(typed)
        );
    }

    #[test]
    fn a_named_slash_glues_to_a_hyphenated_project_folder() {
        let vocabulary = VocabularyMatcher::new(["aria-kit"])
            .unwrap()
            .with_path_names(["aria-kit"], usize::MAX)
            .unwrap();
        let corrected = vocabulary
            .correct_spoken("aria dash kit forward slash src", Writing::Commands)
            .unwrap();
        assert_eq!(corrected.text, "aria-kit/src");
    }

    #[rstest]
    #[case::listed_folder(&["crates"], "crates forward slash aria", "crates/aria")]
    #[case::listed_in_capitals(&["Crates"], "crates forward slash aria", "crates/aria")]
    #[case::unlisted_folder(&["src"], "crates forward slash aria", "crates /aria")]
    #[case::spoken_hyphenated_folder(
        &["build-tools"],
        "build hyphen tools forward slash main",
        "build-tools/main"
    )]
    fn a_named_slash_glues_to_a_project_folder(
        #[case] folders: &[&str],
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        let vocabulary = VocabularyMatcher::default()
            .with_path_names(folders, usize::MAX)
            .unwrap();
        let corrected = vocabulary.correct_spoken(heard, Writing::Commands).unwrap();
        assert_eq!(corrected.text, typed);
    }

    #[rstest]
    #[case::chain("forward slash src forward slash main", "/src/main")]
    #[case::listed_with_commas("Backslash, backslash, confidence.", "\\\\confidence.")]
    #[case::before_a_slash("dot local forward slash share", ".local/share")]
    fn a_symbol_opening_the_dictation_joins_the_word_after(
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        let corrected = VocabularyMatcher::default().correct_spoken(heard, Writing::Commands);
        assert_eq!(
            corrected.map(|corrected| corrected.text).as_deref(),
            Some(typed)
        );
    }

    #[rstest]
    #[case::dot_name("dot env", ".env")]
    #[case::dot_name_in_capitals("Dot ENV", ".env")]
    #[case::suffix("dot com is taken", ".com is taken")]
    #[case::suffix_said_letter_by_letter("dot r s files", ".rs files")]
    #[case::dot_name_after_a_dot_name("dot env dot local", ".env.local")]
    #[case::numbered_name("open part underscore 2 dot rs now", "open part_2.rs now")]
    fn a_dot_opening_the_dictation_joins_a_suffix_or_a_dot_name(
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        let corrected = VocabularyMatcher::default().correct_spoken(heard, Writing::Commands);
        assert_eq!(
            corrected.map(|corrected| corrected.text).as_deref(),
            Some(typed)
        );
    }

    #[rstest]
    #[case::opening_before_a_verb_phrase("dot your i's")]
    #[case::opening_before_an_everyday_word("dot go")]
    #[case::opening_before_a_number("dot five")]
    #[case::after_a_count("I have three dot md files")]
    #[case::after_a_word_before_a_number("page dot five")]
    fn a_dot_stays_a_word_beside_other_words(#[case] heard: &str) {
        assert_eq!(
            VocabularyMatcher::default().correct_spoken(heard, Writing::Commands),
            None
        );
    }

    #[rstest]
    #[case::whole_name_said("open main dot go", "open main.go")]
    #[case::everyday_suffix_in_prose("watch the red dot go dark", "watch the red dot go dark")]
    #[case::everyday_suffix_after_another_name("open lib dot go", "open lib dot go")]
    fn an_everyday_word_joins_only_inside_a_listed_name(#[case] heard: &str, #[case] typed: &str) {
        for vocabulary in [
            VocabularyMatcher::new(["main.go"]).unwrap(),
            listing(&["main.go"]),
        ] {
            let corrected = vocabulary
                .correct_spoken(heard, Writing::Commands)
                .map(|corrected| corrected.text);
            assert_eq!(corrected.as_deref().unwrap_or(heard), typed);
        }
    }

    #[rstest]
    #[case::letter_that_could_finish_a_listed_name("open http_client.r s", &["http_client.rs"])]
    #[case::script_before_its_argument("Rscript analysis.R S", &["analysis.rs"])]
    #[case::source_file_before_a_letter("compile the sqlite3.c C source file", &["sqlite3.cc"])]
    #[case::known_suffix_before_a_letter("node main.js x", &["main.jsx"])]
    #[case::letters_that_could_spell_a_listed_suffix("open index.h t m l", &["Index.html"])]
    fn a_name_written_with_its_dot_keeps_the_words_after_it(
        #[case] heard: &str,
        #[case] names: &[&str],
    ) {
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(names)] {
            assert_eq!(vocabulary.correct_spoken(heard, Writing::Commands), None);
        }
    }

    #[rstest]
    #[case::suffix_said("open cargo dot toml", "open Cargo.toml")]
    #[case::suffix_said_letter_by_letter("open cargo dot t o m l", "open Cargo.toml")]
    #[case::inside_brackets("(cargo dot t o m l)", "(Cargo.toml)")]
    #[case::joined_by_another_symbol("set user underscore id", "set User_ID")]
    #[case::after_a_function_word("open about dot html", "open About.html")]
    #[case::spelled_after_a_function_word("open about dot h t m l", "open About.html")]
    #[case::parts_after_a_function_word("open about dot config dot ts", "open About.config.ts")]
    #[case::everyday_suffix_spelled("open main dot g o", "open Main.go")]
    fn a_joined_name_types_its_listed_spelling(#[case] heard: &str, #[case] typed: &str) {
        let names = [
            "Cargo.toml",
            "User_ID",
            "About.html",
            "About.config.ts",
            "Main.go",
        ];
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            let corrected = vocabulary
                .correct_spoken(heard, Writing::Commands)
                .map(|corrected| corrected.text);
            assert_eq!(corrected.as_deref(), Some(typed));
        }
    }

    #[rstest]
    #[case::longer_listed_name("open main dot c p p", "open main.cpp")]
    #[case::listed_letter("open main dot c now", "open main.c now")]
    #[case::listed_letter_before_an_unlisted_suffix("open main dot c s v", "open main.c s v")]
    #[case::letters_short_of_the_longer_name("open main dot c p now", "open main.c p now")]
    fn letters_after_a_dot_spell_the_longest_listed_name(#[case] heard: &str, #[case] typed: &str) {
        let names = ["main.c", "main.cpp"];
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            let corrected = vocabulary
                .correct_spoken(heard, Writing::Commands)
                .map(|corrected| corrected.text);
            assert_eq!(corrected.as_deref(), Some(typed));
        }
    }

    #[test]
    fn a_dictionary_phrase_and_pair_outrank_a_dictionary_name() {
        let phrase = listing(&["safe-mode", "safe dash mode"]);
        assert_eq!(
            phrase.correct_spoken("enable safe dash mode now", Writing::Commands),
            None
        );
        let parted = listing(&["dot com bubble"]);
        assert_eq!(
            parted
                .correct_spoken(
                    "Visit example dot com. Bubble sort is slow.",
                    Writing::Commands
                )
                .map(|corrected| corrected.text)
                .as_deref(),
            Some("Visit example.com. Bubble sort is slow.")
        );
        let words = vec!["docker-compose".into(), "docker compose".into()];
        let pair = vec![("docker-compose".into(), "docker compose".into())];
        let paired = VocabularyMatcher::compile(&[], PersonalRules::new(words, pair)).unwrap();
        assert_eq!(
            paired
                .correct_spoken("docker-compose up", Writing::Commands)
                .map(|corrected| corrected.text)
                .as_deref(),
            Some("docker compose up")
        );
    }

    #[rstest]
    #[case::opening_symbol("dot env", Preceding::Start, ".env")]
    #[case::opening_run("dot dot forward slash src", Preceding::Start, "../src")]
    #[case::run_after_typed_text("dot forward slash build", Preceding::Text("run"), "./build")]
    #[case::run_after_a_sentence("hyphen hyphen verbose", Preceding::SentenceEnd, "--verbose")]
    fn text_opening_on_a_symbol_that_joins_only_the_word_after_stands_apart(
        #[case] heard: &str,
        #[case] before: Preceding<'_>,
        #[case] typed: &str,
    ) {
        let corrected = VocabularyMatcher::default()
            .correct_spoken_after(heard, before, Writing::Commands, &Language::ENGLISH)
            .unwrap();
        assert_eq!(
            (corrected.text.as_str(), corrected.attachment),
            (typed, Attachment::Spaced)
        );
    }

    #[test]
    fn empty_typed_text_is_nothing_typed() {
        let corrected = VocabularyMatcher::default().correct_spoken_after(
            "dot env",
            Preceding::Text(""),
            Writing::Commands,
            &Language::ENGLISH,
        );
        assert_eq!(
            corrected.map(|corrected| corrected.text).as_deref(),
            Some(".env")
        );
    }

    #[test]
    fn a_symbol_after_a_sentence_end_stays_a_word() {
        let corrected = VocabularyMatcher::default().correct_spoken_after(
            "dot env",
            Preceding::SentenceEnd,
            Writing::Commands,
            &Language::ENGLISH,
        );
        assert_eq!(corrected, None);
    }

    #[test]
    fn a_named_slash_after_a_sentence_end_types_apart() {
        let corrected = VocabularyMatcher::default()
            .correct_spoken_after(
                "forward slash conf",
                Preceding::SentenceEnd,
                Writing::Commands,
                &Language::ENGLISH,
            )
            .unwrap();
        assert_eq!(
            (corrected.text.as_str(), corrected.attachment),
            ("/conf", Attachment::Spaced)
        );
    }

    #[rstest]
    #[case::vocabulary_keeps_its_spelling("open cargo dot toml", "open Cargo.toml")]
    #[case::match_keeps_declared_casing("kit dash pro hyphen test", "Kit-Pro-test")]
    #[case::symbols_beside_a_match("aria-stt and user underscore id", "aria-stt and user_id")]
    #[case::match_spoken_with_a_slash("run ci slash cd", "run CI/CD")]
    #[case::match_spoken_with_a_forward_slash("run ci forward slash cd", "run CI/CD")]
    #[case::match_spoken_with_a_backslash("open tools backslash kit", "open Tools\\Kit")]
    #[case::match_spoken_with_a_name_said_apart("open tools back slash kit", "open Tools\\Kit")]
    fn joins_through_vocabulary(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary =
            VocabularyMatcher::new(["aria-stt", "Cargo.toml", "Kit-Pro", "CI/CD", "Tools\\Kit"])
                .unwrap();
        let corrected = vocabulary
            .correct_spoken(heard, Writing::Commands)
            .map(|corrected| corrected.text);
        assert_eq!(corrected.as_deref().unwrap_or(heard), typed);
    }

    #[rstest]
    #[case::underscore("call user", "underscore id", Some(("_id", true)))]
    #[case::chain("max", "underscore retry underscore count", Some(("_retry_count", true)))]
    #[case::dot_after_a_digit("2", "dot 5", Some((".5", true)))]
    #[case::hyphen_before_a_digit("3", "hyphen 5", Some(("-5", true)))]
    #[case::slash_before_a_digit("24", "forward slash 7", Some(("/7", true)))]
    #[case::numbers_around_a_slash("", "one forward slash two", Some(("1/2", false)))]
    #[case::hyphen_before_a_number_word("utf", "hyphen sixteen", Some(("-16", true)))]
    #[case::hyphen_before_a_long_number("version", "hyphen twenty five", Some(("-25", true)))]
    #[case::hyphen_after_a_symbol_word("the end, underscore", "hyphen twenty", Some(("hyphen 20", false)))]
    #[case::digits_after_digits_typed("30", "dot one zero zero", Some((".100", true)))]
    #[case::digits_after_an_opening_symbol("python", "underscore three dot twelve", Some(("_3.12", true)))]
    #[case::space_typed_after("src ", "forward slash main", Some(("/main", false)))]
    #[case::line_break_typed_after("src\n", "forward slash main", Some(("/main", false)))]
    #[case::slash_the_recognizer_typed_last("run it /", "compact", None)]
    #[case::path_typed_last("/Users", "forward slash x", Some(("/x", true)))]
    #[case::english_word_typed_last("run", "forward slash review", Some(("/review", false)))]
    #[case::punctuation_typed("user,", "underscore id", None)]
    #[case::suffix_after_a_name("press", "dot rs now", Some((".rs now", true)))]
    #[case::spelled_suffix_after_a_name("press", "dot r s now", Some((".rs now", true)))]
    #[case::suffix_after_a_joined_name("http_client", "dot rs", Some((".rs", true)))]
    #[case::suffix_after_a_function_word("the", "dot com bubble", None)]
    #[case::plain_word_after_a_dot("red", "dot appeared", None)]
    #[case::number_after_a_word("version", "dot five", None)]
    #[case::number_word_after_digits_in_a_name("v2", "dot five", Some((".5", true)))]
    #[case::written_decimal_after_digits("3", ".5", None)]
    #[case::written_suffix_after_a_name("example", ".com now", None)]
    #[case::written_suffix_after_a_numbered_name("report2", ".pdf", None)]
    #[case::written_suffix_after_a_count("2", ".pdf files", Some((".pdf files", false)))]
    #[case::suffix_after_a_number_with_a_dot("2026.11", "dot csv", Some((".csv", true)))]
    fn opens_onto_the_word_typed_before(
        #[case] before: &str,
        #[case] heard: &str,
        #[case] typed: Option<(&str, bool)>,
    ) {
        let corrected = VocabularyMatcher::default().correct_spoken_after(
            heard,
            if before.is_empty() {
                Preceding::Start
            } else {
                Preceding::Text(before)
            },
            Writing::Commands,
            &Language::ENGLISH,
        );
        assert_eq!(
            corrected.as_ref().map(|corrected| (
                corrected.text.as_str(),
                corrected.attachment == Attachment::Joined
            )),
            typed
        );
    }

    #[test]
    fn a_term_never_reads_across_the_word_typed_before() {
        let vocabulary = VocabularyMatcher::new(["New York"]).unwrap();
        assert_eq!(
            vocabulary.correct_spoken_after(
                "york",
                Preceding::Text("new"),
                Writing::Commands,
                &Language::ENGLISH
            ),
            None
        );
    }

    #[test]
    fn personal_rules_get_what_no_join_claimed() {
        let personal = PersonalRules::new(vec![], vec![("teh".into(), "the".into())]);
        let vocabulary = VocabularyMatcher::compile(&[], personal).unwrap();
        assert_eq!(
            vocabulary
                .correct_spoken("teh user underscore id", Writing::Commands)
                .map(|corrected| corrected.text)
                .as_deref(),
            Some("the user_id")
        );
    }

    #[test]
    fn a_suffix_a_personal_rule_typed_keeps_its_spelling() {
        let personal = PersonalRules::new(vec![], vec![("myformat".into(), "PDF".into())]);
        let vocabulary = VocabularyMatcher::compile(&[], personal).unwrap();
        assert_eq!(
            vocabulary
                .correct_spoken("open input dot myformat", Writing::Commands)
                .map(|corrected| corrected.text)
                .as_deref(),
            Some("open input.PDF")
        );
    }

    #[test]
    fn term_correction_never_joins() {
        let vocabulary = VocabularyMatcher::new(["aria-stt"]).unwrap();
        assert_eq!(vocabulary.correct("user underscore id"), None);
    }

    #[test]
    fn a_cancelled_layer_stops_with_the_text_unchanged() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let mut text = "user underscore id".to_owned();
        assert!(JoinSymbols.apply(&mut text, &cancel).is_err());
        assert_eq!(text, "user underscore id");
    }
}
