//! Words said again by accident: "send the the report".

use std::mem;

use super::super::sentences::{RepeatEnd, SentenceBoundary, ends_sentence, without_closing_mark};
use super::super::{DroppedWords, Language};
use super::letter_words::{is_capital, is_spelled_letter};
use super::number_words::{is_number_word, is_oh};
use super::removal::{Kept, Word, rendered, words};
use super::symbol_words::names_a_symbol;
use super::vocabulary::is_english;
use super::{Layer, TranscriptionError};
use crate::cancel::CancelToken;

const MAX_REPEAT_WORDS: usize = 3;

/// The words of a repeat, and the one before it.
const MAX_CONTEXT_WORDS: usize = MAX_REPEAT_WORDS + 1;

/// "A win win situation", "she had had enough", "give her her keys".
const DOUBLED_ON_PURPOSE: &[&str] = &[
    "again", "aye", "big", "blah", "boo", "bye", "chop", "come", "exactly", "far", "go", "good",
    "goody", "ha", "had", "hear", "help", "her", "hey", "hi", "hip", "hush", "knock", "la", "long",
    "look", "lose", "many", "more", "much", "never", "night", "no", "now", "nudge", "ok", "okay",
    "please", "pretty", "quick", "really", "stop", "super", "sure", "there", "tick", "too", "try",
    "very", "wait", "way", "well", "win", "wink", "wow", "yeah", "yep", "yes",
];

/// Never names, so a capital doesn't keep their repeat. "will" is left out:
/// "Will Will be there?".
const SMALL_WORDS: &[&str] = &[
    "a", "about", "am", "an", "and", "are", "as", "at", "be", "because", "but", "by", "can",
    "could", "did", "do", "does", "for", "from", "has", "have", "he", "her", "his", "how", "i",
    "if", "in", "into", "is", "it", "its", "my", "of", "on", "or", "our", "she", "should", "so",
    "that", "the", "their", "then", "there", "these", "they", "this", "those", "to", "was", "we",
    "were", "what", "when", "where", "which", "while", "who", "why", "with", "would", "you",
    "your",
];

/// After "that that", these make the second one a subject: "I know that that
/// is true". The others don't: "the files that that are broken".
const VERBS_AFTER_THAT: &[&str] = &[
    "can", "could", "did", "does", "had", "has", "is", "may", "means", "might", "must", "shall",
    "should", "was", "will", "would",
];

/// Words said twice in a name are short: "mahi mahi", but not "deployment".
const MAX_DOUBLED_NAME_LETTERS: usize = 6;

/// Drops words a speaker said again by accident: one word, or a phrase of two
/// or three that opens on a word like "I" or "the" and goes on after. "send the
/// the report", "I want I want to go".
///
/// A repeat stays when a mark ends the word before it. So do the ones usually
/// meant: common emphasis ("very very"), names ("Bora Bora"), numbers, spelled
/// letters, symbols ("slash slash"), "what it is is" and "I know that that is".
/// A short word it doesn't know stays too. Anything else may drop even when
/// meant, as in "log in in the morning" or "how old do you have to be to be
/// hired".
///
/// Apply it after [`RemoveHesitations`](super::RemoveHesitations). A filler
/// between the words, as in "the um the", hides the repeat. For segments as
/// they stream, use
/// [`SegmentCorrector::without_repeats`](super::SegmentCorrector::without_repeats),
/// which sees a repeat split across two of them.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveRepeats;

impl Layer for RemoveRepeats {
    fn apply(&self, text: &mut String, _cancel: &CancelToken) -> Result<(), TranscriptionError> {
        StreamedRepeats::default().scan(text, Unscanned::default(), AfterText::Nothing);
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        language.is_english()
    }
}

/// Scans each word of a stream once, against the ones before it, and drops it
/// when it repeats them. A word more speech may still turn into a repeat waits
/// to be scanned again.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct StreamedRepeats {
    context: Vec<Word>,
    /// The word after each break so far. Counts from the start of `context`,
    /// and past its end into the words deferred.
    breaks: Vec<usize>,
    /// How the next segment joins the last word heard.
    join: Join,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Join {
    #[default]
    Straight,
    /// After a comma, dropped words, or a pause long enough to move on. Nothing
    /// repeats across it.
    Break,
    /// A break before text with words dropped somewhere inside. Any repeat in
    /// it may be two things said apart.
    Splice,
}

#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Unscanned {
    /// The byte the words to scan start from.
    pub(super) from: usize,
    /// The byte where the last segment joined the words before it. `None` when
    /// none did.
    pub(super) joined_at: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterText {
    Nothing,
    MoreSpeech,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Scan {
    pub(super) dropped: Option<DroppedRepeats>,
    /// The byte from which the last words wait.
    pub(super) waits_from: Option<usize>,
    /// Only the next word tells whether they repeat, however long it takes.
    pub(super) waits_through_pause: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DroppedRepeats {
    /// The byte where the first dropped word was.
    pub(super) at: usize,
    /// How a repeat of the last word recorded ended. That word now owes the
    /// same ending.
    pub(super) end: Option<RepeatEnd>,
}

impl StreamedRepeats {
    /// Records how the speech went on after the last word heard. That word is
    /// the last one recorded, unless words `wait`.
    pub(super) fn record_boundary(&mut self, boundary: SentenceBoundary, wait: bool) {
        match boundary {
            SentenceBoundary::Unknown => {}
            SentenceBoundary::GoesOn | SentenceBoundary::GoesOnAfterComma => {
                if let Some(last) = self.context.last_mut().filter(|_| !wait) {
                    last.text.truncate(without_closing_mark(&last.text).len());
                }
                if boundary == SentenceBoundary::GoesOnAfterComma && self.join == Join::Straight {
                    self.join = Join::Break;
                }
            }
            SentenceBoundary::Ended | SentenceBoundary::Marked(_) => {
                self.context.clear();
                self.breaks.clear();
            }
        }
    }

    pub(super) fn record_break(&mut self) {
        self.join = Join::Break;
    }

    pub(super) fn record_dropped(&mut self, dropped_words: DroppedWords) {
        match dropped_words {
            DroppedWords::Nowhere => {}
            DroppedWords::Before => self.join = Join::Break,
            DroppedWords::Inside => self.join = Join::Splice,
        }
    }

    pub(super) fn take_join(&mut self) -> Join {
        let after = match self.join {
            Join::Splice => Join::Break,
            Join::Straight | Join::Break => Join::Straight,
        };
        mem::replace(&mut self.join, after)
    }

    pub(super) fn record(&mut self, text: &str) {
        self.context.extend(words(text));
        let extra = self.context.len().saturating_sub(MAX_CONTEXT_WORDS);
        self.context.drain(..extra);
        self.breaks.retain_mut(|at| {
            *at = at.saturating_sub(extra);
            *at > 0
        });
    }

    pub(super) fn scan(
        &mut self,
        text: &mut String,
        unscanned: Unscanned,
        after: AfterText,
    ) -> Scan {
        let said = words(text);
        let mut scanned = 0;
        let mut joined = None;
        let mut start = text.len() - text.trim_start().len();
        for (index, word) in said.iter().enumerate() {
            if start < unscanned.from {
                scanned = index + 1;
            }
            // A word the join falls inside was put together from both sides.
            let joins = unscanned
                .joined_at
                .is_some_and(|join| join <= start && text[join..start].trim().is_empty());
            if joins && joined.is_none() {
                joined = Some(index);
            }
            start += word.rendered_len();
        }
        let join = unscanned.joined_at.map(|_| self.take_join());
        let recorded = self.context.len();
        let Slips {
            dropped_from,
            waiting,
        } = self.drop_slips(said, scanned, joined.zip(join).as_slice(), after);
        let (typed, own) = self.context.split_at(recorded);
        let dropped = dropped_from.map(|from| DroppedRepeats {
            at: own[..from - recorded].iter().map(Word::rendered_len).sum(),
            end: (from == recorded)
                .then(|| typed.last())
                .flatten()
                .and_then(|last| RepeatEnd::of(&last.text)),
        });
        if dropped.is_some() {
            *text = rendered(own);
        }
        let waiting_bytes: usize = own[own.len() - waiting.count..]
            .iter()
            .map(Word::rendered_len)
            .sum();
        self.context.truncate(recorded);
        Scan {
            dropped,
            waits_from: (waiting.count > 0).then(|| text.len() - waiting_bytes),
            waits_through_pause: waiting.through_pause,
        }
    }

    /// Adds `said` to the context without its slips. The first `scanned` words
    /// stay. Each of `joins` says how the word at its index follows the one
    /// before.
    fn drop_slips(
        &mut self,
        said: Vec<Word>,
        scanned: usize,
        joins: &[(usize, Join)],
        after: AfterText,
    ) -> Slips {
        let recorded = self.context.len();
        // A repeat takes no word before this one.
        let mut first_unscanned = recorded;
        let mut kept = Kept::default();
        kept.words = mem::take(&mut self.context);
        let mut dropped_from = None;
        let mut is_spliced = false;
        let mut joins = joins.iter().peekable();
        let mut said = said.into_iter().enumerate().peekable();
        while let Some((index, word)) = said.next() {
            let at = kept.words.len();
            while let Some((_, join)) = joins.next_if(|(joined, _)| *joined == index) {
                is_spliced = *join == Join::Splice;
                if *join != Join::Straight {
                    self.breaks.push(at);
                    first_unscanned = at;
                }
            }
            if index < scanned || is_spliced {
                first_unscanned = at + 1;
            }
            let ends_phrase = joins
                .clone()
                .take_while(|(joined, _)| *joined == index + 1)
                .any(|(_, join)| *join != Join::Straight);
            let next = match Next::after(&word, said.peek().map(|(_, next)| next), after) {
                Next::Word(next) if ends_phrase => Next::AcrossBreak(next),
                next => next,
            };
            kept.push(word);
            let so_far = Said {
                words: &kept.words,
                recorded,
                first_unscanned,
                breaks: &self.breaks,
            };
            if let Some(Repeat::Slip(count)) = so_far.repeat_at_end(next) {
                let repeat = kept.words.split_off(kept.words.len() - count);
                let from = kept.words.len();
                dropped_from = Some(dropped_from.map_or(from, |first: usize| first.min(from)));
                for word in &repeat {
                    kept.drop(word);
                }
            }
        }
        let waiting = match after {
            AfterText::Nothing => Waiting::default(),
            AfterText::MoreSpeech => Said {
                words: &kept.words,
                recorded,
                first_unscanned,
                breaks: &self.breaks,
            }
            .waiting(),
        };
        self.context = kept.words;
        Slips {
            dropped_from,
            waiting,
        }
    }

    pub(super) fn finish(mut self, said: Vec<Word>, joins: &[(usize, Join)]) -> String {
        self.drop_slips(said, 0, joins, AfterText::Nothing);
        rendered(&self.context)
    }
}

struct Slips {
    dropped_from: Option<usize>,
    waiting: Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeat {
    /// This many words, by accident.
    Slip(usize),
    /// This many words. "I I think" repeats, and "I I S" spells.
    NextWordDecides(usize),
}

#[derive(Clone, Copy)]
enum Next<'w> {
    Word(&'w Word),
    /// A break ends a phrase, but the next word can still decide "that that".
    AcrossBreak(&'w Word),
    /// Punctuation, then maybe a word, or nothing at all.
    Stop(Option<&'w Word>),
    Unheard,
}

impl<'w> Next<'w> {
    fn after(word: &Word, next: Option<&'w Word>, after: AfterText) -> Self {
        // A segment decoded alone ends as a sentence, whatever comes next.
        let is_open =
            !word.ends_with_punctuation() || (next.is_none() && ends_sentence(&word.text));
        match next {
            Some(next) if is_open => Self::Word(next),
            None if is_open && after == AfterText::MoreSpeech => Self::Unheard,
            next => Self::Stop(next),
        }
    }
}

#[derive(Default)]
struct Waiting {
    count: usize,
    through_pause: bool,
}

#[derive(Clone, Copy)]
struct Said<'w> {
    words: &'w [Word],
    /// How many at the start are already typed.
    recorded: usize,
    first_unscanned: usize,
    breaks: &'w [usize],
}

impl Said<'_> {
    fn repeat_at_end(&self, next: Next<'_>) -> Option<Repeat> {
        let words = self.words;
        (1..=MAX_REPEAT_WORDS).find_map(|count| {
            let at = words.len().checked_sub(count)?;
            if at < self.first_unscanned || !self.can_restart(at, count) {
                return None;
            }
            let (kept, again) = words.split_at(at);
            let (last, inner) = again.split_last()?;
            if !same_words(&kept[at - count..], again) || !is_unbroken(inner) {
                return None;
            }
            // The word already typed can't take over a mark like "...".
            if at == self.recorded && RepeatEnd::of(&last.text).is_none() {
                return None;
            }
            let (before, first) = kept.split_at(at - count);
            match count {
                1 => read_word_again(word_before(before), last, next),
                _ => read_phrase_again(word_before(before), first, next),
            }
        })
    }

    /// Whether words said from `at` on may start over the `count` before them.
    fn can_restart(&self, at: usize, count: usize) -> bool {
        at.checked_sub(count).is_some_and(|from| {
            is_unbroken(&self.words[from..at])
                && !self
                    .breaks
                    .iter()
                    .any(|after_break| (from + 1..=at).contains(after_break))
        })
    }

    fn waiting(&self) -> Waiting {
        let mut waiting = Waiting::default();
        let mut said = *self;
        // Once undecided words drop, the ones before them end the text.
        while let Some(last) = said.words.last()
            && let next = Next::after(last, None, AfterText::MoreSpeech)
            && let Some(Repeat::NextWordDecides(count)) = said.repeat_at_end(next)
        {
            waiting.through_pause |= count == 1 && waiting.count == 0;
            waiting.count += count;
            said.words = &said.words[..said.words.len() - count];
        }
        waiting.count += (1..MAX_REPEAT_WORDS)
            .rev()
            .find(|count| said.may_open_a_repeat(*count))
            .unwrap_or(0);
        waiting
    }

    /// Whether the last `count` words open a longer phrase said again: "I" of
    /// "I want I".
    fn may_open_a_repeat(&self, count: usize) -> bool {
        let Some(at) = self
            .words
            .len()
            .checked_sub(count)
            .filter(|at| *at >= self.first_unscanned)
        else {
            return false;
        };
        let (kept, opening) = self.words.split_at(at);
        let is_open = opening.split_last().is_some_and(|(last, inner)| {
            is_unbroken(inner)
                && matches!(
                    Next::after(last, None, AfterText::MoreSpeech),
                    Next::Unheard
                )
        });
        is_open
            && (count + 1..=MAX_REPEAT_WORDS).any(|length| {
                if !self.can_restart(at, length) {
                    return false;
                }
                let (before, phrase) = kept.split_at(at - length);
                same_words(&phrase[..count], opening) && may_start_over(word_before(before), phrase)
            })
    }
}

fn same_words(first: &[Word], again: &[Word]) -> bool {
    first.iter().zip(again).all(|(first, again)| {
        let lower = |word| str::chars(word).flat_map(char::to_lowercase);
        !first.spoken().is_empty() && lower(first.spoken()).eq(lower(again.spoken()))
    })
}

fn is_unbroken(words: &[Word]) -> bool {
    !words.iter().any(Word::ends_with_punctuation)
}

/// The last of `words`, unless a mark sets it apart from what follows.
fn word_before(words: &[Word]) -> Option<&Word> {
    words.last().filter(|word| !word.ends_with_punctuation())
}

/// Reads `word`, said again right after itself. `before` came before both.
fn read_word_again(before: Option<&Word>, word: &Word, next: Next<'_>) -> Option<Repeat> {
    let core = word.core();
    let spells = |word: &Word| is_spelled_letter(word.spoken());
    if spells(word) || !is_plain_word(&core) || DOUBLED_ON_PURPOSE.contains(&core.as_str()) {
        return None;
    }
    // A letter that is also a word stays beside spelled letters: "A A P I",
    // "A A, B B".
    if is_capital(word.spoken()) {
        if before.is_some_and(spells) {
            return None;
        }
        match next {
            Next::Word(next) | Next::AcrossBreak(next) | Next::Stop(Some(next)) if spells(next) => {
                return None;
            }
            Next::Unheard => return Some(Repeat::NextWordDecides(1)),
            Next::Word(_) | Next::AcrossBreak(_) | Next::Stop(_) => {}
        }
    }
    let is_meant = match core.as_str() {
        // "What it is is a bug", but "the problem is is the cache".
        "is" => before.is_some_and(|before| {
            matches!(
                before.core().as_str(),
                "he" | "it" | "she" | "that" | "this"
            )
        }),
        // "I'm so so sorry", but "so so I think".
        "so" => before.is_some(),
        // "I know that that is true", but "I think that that we should" and,
        // opening a clause, "that that is great".
        "that" if before.is_none() => false,
        "that" => match next {
            Next::Word(next) | Next::AcrossBreak(next) => {
                VERBS_AFTER_THAT.contains(&affirmative(&next.core()))
            }
            Next::Stop(_) => false,
            Next::Unheard => return Some(Repeat::NextWordDecides(1)),
        },
        // A capital opens a name or a new sentence.
        _ => !is_small_word(&core) && word.spoken().starts_with(char::is_uppercase),
    };
    (!is_meant).then_some(Repeat::Slip(1))
}

/// Reads `phrase`, said again right after itself. `before` came before both.
fn read_phrase_again(before: Option<&Word>, phrase: &[Word], next: Next<'_>) -> Option<Repeat> {
    if !may_start_over(before, phrase) {
        return None;
    }
    match next {
        // "I love you I love you."
        Next::Stop(_) | Next::AcrossBreak(_) => None,
        Next::Unheard => Some(Repeat::NextWordDecides(phrase.len())),
        Next::Word(_) => Some(Repeat::Slip(phrase.len())),
    }
}

fn may_start_over(before: Option<&Word>, phrase: &[Word]) -> bool {
    let [opening, .., last] = phrase else {
        return false;
    };
    let last = last.core();
    // "This and this and that", "over and over and over".
    let goes_on = last == "and" || before.is_some_and(|before| before.core() == last);
    !goes_on
        && is_small_word(&opening.core())
        && phrase
            .iter()
            .all(|word| is_plain_word(&word.core()) && !is_spelled_letter(word.spoken()))
}

fn is_plain_word(core: &str) -> bool {
    let is_spoken = !core.is_empty() && core.chars().all(|c| c.is_alphabetic() || c == '\'');
    is_spoken
        && !is_number_word(core)
        && !is_oh(core)
        && !names_a_symbol(core)
        && (core.contains('\'')
            || is_small_word(core)
            || core.chars().count() > MAX_DOUBLED_NAME_LETTERS
            || is_english(core))
}

fn is_small_word(core: &str) -> bool {
    let verb = affirmative(core);
    let stem = verb.split_once('\'').map_or(verb, |(stem, _)| stem);
    SMALL_WORDS.contains(&stem)
}

fn affirmative(core: &str) -> &str {
    match core {
        "ain't" => "is",
        "can't" => "can",
        "shan't" => "shall",
        "won't" => "will",
        core => core.strip_suffix("n't").unwrap_or(core),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::LazyLock;

    use rstest::rstest;

    use super::super::super::sentences::HeardBoundary;
    use super::super::super::{DroppedWords, TranscriptSegment};
    use super::super::vocabulary::PersonalRules;
    use super::super::{SegmentCorrector, VocabularyMatcher};
    use super::*;

    fn dropping_repeats() -> SegmentCorrector<'static> {
        static NO_TERMS: LazyLock<VocabularyMatcher> = LazyLock::new(VocabularyMatcher::default);
        SegmentCorrector::new(&NO_TERMS).without_repeats()
    }

    fn whole(heard: &str) -> String {
        let mut text = heard.to_owned();
        RemoveRepeats
            .apply(&mut text, &CancelToken::never())
            .unwrap();
        text
    }

    fn streamed(pieces: &[&str]) -> String {
        let mut corrector = dropping_repeats();
        for piece in pieces {
            let _ = corrector.push(piece, &HeardBoundary::Unknown);
        }
        corrector.finish().text
    }

    fn streamed_after(pieces: &[(HeardBoundary, &str)]) -> String {
        let mut corrector = dropping_repeats();
        for (boundary, piece) in pieces {
            let _ = corrector.push(piece, boundary);
        }
        corrector.finish().text
    }

    fn streamed_around_drops(pieces: &[(&str, DroppedWords)]) -> String {
        let mut corrector = dropping_repeats();
        for (piece, dropped_words) in pieces {
            let segment = TranscriptSegment::new(*piece, None)
                .unwrap()
                .with_dropped_words(*dropped_words);
            let _ = corrector.push_sourced(&segment, piece);
        }
        corrector.finish().text
    }

    #[rstest]
    #[case::word("send the the report", "send the report")]
    #[case::capital("The the report", "The report")]
    #[case::content_word("please open open the project", "please open the project")]
    #[case::contraction("it's it's broken", "it's broken")]
    #[case::many("we we we need time", "we need time")]
    #[case::pronoun("I I think", "I think")]
    #[case::pronoun_after_a_letter_word("plan A I I think", "plan A I think")]
    #[case::double_is("the problem is is the cache", "the problem is the cache")]
    #[case::opening_so("so so I think", "so I think")]
    #[case::phrase("I want I want to go", "I want to go")]
    #[case::long_phrase("we need to we need to fix it", "we need to fix it")]
    #[case::negative_opening("don't we don't we just go", "don't we just go")]
    #[case::stuttered_long_phrase("we need to we we need to fix it", "we need to fix it")]
    #[case::phrase_after_a_clause("I mean we could we could order it", "I mean we could order it")]
    #[case::long_unknown_word("the deployment deployment failed", "the deployment failed")]
    #[case::that("I think that that we should go", "I think that we should go")]
    #[case::opening_that("that that would be great", "that would be great")]
    #[case::closing_that("I know about that that. Is it on?", "I know about that. Is it on?")]
    #[case::closing_mark("send it it.", "send it.")]
    #[case::word_after_a_sentence("What is it? Is is it on", "What is it? Is it on")]
    #[case::phrase_after_a_sentence(
        "I did this. In this in this case we go",
        "I did this. In this case we go"
    )]
    fn a_slip_drops_whole_and_streamed(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(whole(heard), typed);
        assert_split_anywhere(heard, typed);
    }

    #[rstest]
    #[case::emphasis("a very very long day")]
    #[case::so("I'm so so sorry")]
    #[case::half_capitalized_name("he was sent to sing Sing")]
    #[case::unknown_word("order the mahi mahi")]
    #[case::slash("colon slash slash admin")]
    #[case::that("I know that that is true")]
    #[case::that_with_a_negative("I know that that can't be right")]
    #[case::cleft("what it is is a bug")]
    #[case::comma("fix the, the build")]
    #[case::statement("yes I do I do")]
    #[case::open_list("we tried this and this and that")]
    #[case::over_and_over("over and over and over again")]
    #[case::thanks("thank you thank you so much")]
    fn a_meant_repeat_stays_whole_and_streamed(#[case] heard: &str) {
        assert_eq!(whole(heard), heard);
        assert_split_anywhere(heard, heard);
    }

    #[rstest]
    #[case::digits("dial five five five")]
    #[case::plus("C plus plus")]
    #[case::letters("H T T P S")]
    #[case::letter_words_before("A A P I")]
    #[case::letter_words_after("use A S C I I.")]
    #[case::letters_after_a_comma("spell A A, B C")]
    fn numbers_letters_and_symbols_stay(#[case] heard: &str) {
        assert_eq!(whole(heard), heard);
    }

    #[test]
    fn a_letter_said_again_waits_to_see_if_it_spells() {
        assert_eq!(streamed(&["use A S C I", "I now"]), "use A S C I I now");
        assert_eq!(streamed(&["plan", "I", "I", "think"]), "plan I think");
    }

    #[rstest]
    #[case("the (the report)", "the (report)")]
    #[case("the the, report", "the, report")]
    fn a_dropped_word_leaves_its_marks(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(whole(heard), typed);
    }

    #[test]
    fn words_that_may_start_over_wait_and_go_out_once_they_do_not() {
        let mut corrector = dropping_repeats();
        let mut typed = |piece| {
            corrector
                .push(piece, &HeardBoundary::GoesOn)
                .map(|typed| typed.text)
        };
        assert_eq!(typed("I think").as_deref(), Some("I think"));
        assert_eq!(typed("I"), None);
        assert_eq!(typed("should go").as_deref(), Some("I should go"));
    }

    #[rstest]
    #[case::period(&["send it", "it.", "It works"], "send it. It works")]
    #[case::question(&["can you send it", "it? Thanks"], "can you send it? Thanks")]
    #[case::comma(&["send it", "it, then rest"], "send it, then rest")]
    #[case::comma_alone(&["send it", "it,", "it works"], "send it, it works")]
    #[case::comma_last(&["send it", "it,"], "send it")]
    #[case::other_mark(&["send it", "it... Then rest"], "send it it... Then rest")]
    fn a_dropped_repeat_ends_the_word_before_it(#[case] pieces: &[&str], #[case] typed: &str) {
        assert_eq!(streamed(pieces), typed);
    }

    #[rstest]
    #[case::mark(&["it?"], "can you send it?")]
    #[case::mark_and_more(&["it? Thanks"], "can you send it? Thanks")]
    #[case::no_mark(&["it", "today"], "can you send it today")]
    fn a_dropped_repeat_replaces_the_mark_owed(#[case] pieces: &[&str], #[case] typed: &str) {
        let mut heard = vec![(HeardBoundary::Unknown, "can you send it.")];
        heard.extend(pieces.iter().map(|piece| (HeardBoundary::GoesOn, *piece)));
        assert_eq!(streamed_after(&heard), typed);
    }

    #[test]
    fn a_dropped_repeat_keeps_its_comma_before_a_new_sentence() {
        let heard = [
            (HeardBoundary::Unknown, "send it"),
            (HeardBoundary::Unknown, "it,"),
            (HeardBoundary::Ended, "Then rest"),
        ];
        assert_eq!(streamed_after(&heard), "send it, Then rest");
    }

    #[rstest]
    #[case::alone(&["send it", "it."], "send it.")]
    #[case::with_more(&["send it", "it. Then rest."], "send it. Then rest.")]
    #[case::then_more(&["send it", "it.", "Then rest."], "send it. Then rest.")]
    fn a_dropped_repeat_keeps_its_mark_when_marks_type_as_decoded(
        #[case] pieces: &[&str],
        #[case] typed: &str,
    ) {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::keeping_marks(&vocabulary).without_repeats();
        for piece in pieces {
            let _ = corrector.push(piece, &HeardBoundary::Unknown);
        }
        assert_eq!(corrector.finish().text, typed);
    }

    #[rstest]
    #[case::meant("is true", "I know that that is true")]
    #[case::slip("we should go", "I know that we should go")]
    fn a_pause_leaves_a_repeat_the_next_word_decides(#[case] rest: &str, #[case] typed: &str) {
        let mut corrector = dropping_repeats();
        let _ = corrector.push("I know that", &HeardBoundary::Unknown);
        let _ = corrector.push("that", &HeardBoundary::GoesOn);
        assert_eq!(corrector.release_paused(), None);
        let _ = corrector.push(rest, &HeardBoundary::GoesOn);
        assert_eq!(corrector.finish().text, typed);
    }

    /// The person may have moved the caret, or taken "the report" back.
    #[test]
    fn nothing_said_after_a_pause_repeats_the_words_before_it() {
        let mut corrector = dropping_repeats();
        let _ = corrector.push("please fix the report", &HeardBoundary::Unknown);
        assert_eq!(corrector.release_paused(), None);
        let _ = corrector.push("the report is is late", &HeardBoundary::GoesOn);
        assert_eq!(
            corrector.finish().text,
            "please fix the report the report is late"
        );
    }

    #[test]
    fn a_word_waiting_to_repeat_splits_no_learned_form() {
        let rules = PersonalRules::new(vec![], vec![("be to be".into(), "B2B".into())]);
        let vocabulary = VocabularyMatcher::compile(&[], rules).unwrap();
        let mut corrector = SegmentCorrector::new(&vocabulary).without_repeats();
        for piece in ["this is a be to be", "product"] {
            let _ = corrector.push(piece, &HeardBoundary::GoesOn);
        }
        assert_eq!(corrector.finish().text, "this is a B2B product");
    }

    #[rstest]
    #[case::released(&["I like it", "it works"], "I like it it works")]
    #[case::deferred(&["I think I", "think so"], "I think I think so")]
    #[case::deferred_by_a_step(&["it costs ten dollars", "dollars are fine"], "it costs $10 dollars are fine")]
    #[case::still_joins(&["it costs twenty", "one dollars"], "it costs $21")]
    #[case::phrase_waiting(&["yes I do I do", "okay next"], "yes I do I do okay next")]
    fn words_after_dropped_ones_repeat_nothing(#[case] pieces: &[&str], #[case] typed: &str) {
        let pieces: Vec<_> = pieces
            .iter()
            .map(|piece| (*piece, DroppedWords::Before))
            .collect();
        assert_eq!(streamed_around_drops(&pieces), typed);
    }

    #[test]
    fn a_segment_with_words_dropped_inside_repeats_nothing() {
        let pieces = [
            ("fix the report", DroppedWords::Nowhere),
            ("the report is is late I think I", DroppedWords::Inside),
            ("think so so do do it it", DroppedWords::Nowhere),
        ];
        assert_eq!(
            streamed_around_drops(&pieces),
            "fix the report the report is is late I think I think so so do it"
        );
    }

    #[rstest]
    #[case::dropped(
        &[("fix the", DroppedWords::Nowhere), ("report", DroppedWords::Before), ("the report is is late", DroppedWords::Nowhere)],
        "fix the report the report is late"
    )]
    #[case::spliced(
        &[("fix the", DroppedWords::Nowhere), ("draft", DroppedWords::Inside), ("report", DroppedWords::Nowhere), ("the report is is late", DroppedWords::Nowhere)],
        "fix the draft report the report is late"
    )]
    #[case::known_after_a_splice(
        &[("you know", DroppedWords::Inside), ("that that is true", DroppedWords::Nowhere)],
        "you know that that is true"
    )]
    #[case::phrase_before_a_splice(
        &[("yes I do I do", DroppedWords::Nowhere), ("okay next", DroppedWords::Inside)],
        "yes I do I do okay next"
    )]
    fn dropped_words_still_count_once_the_next_ones_are_typed(
        #[case] pieces: &[(&str, DroppedWords)],
        #[case] typed: &str,
    ) {
        assert_eq!(streamed_around_drops(pieces), typed);
    }

    #[test]
    fn a_pause_still_counts_once_the_next_words_are_typed() {
        let mut corrector = dropping_repeats();
        let _ = corrector.push("on the", &HeardBoundary::Unknown);
        assert_eq!(corrector.release_paused(), None);
        let _ = corrector.push("table", &HeardBoundary::GoesOn);
        let _ = corrector.push("the table is is set", &HeardBoundary::GoesOn);
        assert_eq!(corrector.finish().text, "on the table the table is set");
    }

    #[test]
    fn a_new_sentence_repeats_nothing() {
        let heard = [
            (HeardBoundary::Unknown, "call me then"),
            (HeardBoundary::between("then.", Some("Then")), "Then rest"),
        ];
        assert_eq!(streamed_after(&heard), "call me then. Then rest");
    }

    #[rstest]
    #[case::clause("if you do", "do it today", "if you do do it today")]
    #[case::closed("if you do.", "do it today", "if you do do it today")]
    #[case::deferred("do what you do", "do it well", "do what you do do it well")]
    #[case::complete_phrase("yes I do I do", "okay next", "yes I do I do okay next")]
    #[case::single_word("I know that that", "is true", "I know that that is true")]
    #[case::deferred_by_a_step("when I get back", "back it up", "when I get back back it up")]
    #[case::not_a_clause_start("I'm", "so so sorry", "I'm so so sorry")]
    fn a_comma_decoded_after_its_word_was_typed_keeps_a_meant_repeat(
        #[case] first: &str,
        #[case] second: &str,
        #[case] typed: &str,
    ) {
        let heard = [
            (HeardBoundary::Unknown, first),
            (HeardBoundary::GoesOnAfterComma, second),
        ];
        assert_eq!(streamed_after(&heard), typed);
    }

    #[rstest]
    #[case::typed("if you do", "do it today", "if you do do it today")]
    #[case::deferred("when I get back", "back it up", "when I get back back it up")]
    fn a_comma_before_a_segment_with_no_words_still_keeps_a_meant_repeat(
        #[case] first: &str,
        #[case] second: &str,
        #[case] typed: &str,
    ) {
        let heard = [
            (HeardBoundary::Unknown, first),
            (HeardBoundary::GoesOnAfterComma, ""),
            (HeardBoundary::GoesOn, second),
        ];
        assert_eq!(streamed_after(&heard), typed);
    }

    #[test]
    fn a_comma_still_counts_once_the_words_after_it_wait() {
        let heard = [
            (HeardBoundary::Unknown, "when I get back"),
            (HeardBoundary::GoesOnAfterComma, "back"),
            (HeardBoundary::GoesOn, "up the database"),
        ];
        assert_eq!(
            streamed_after(&heard),
            "when I get back back up the database"
        );
    }

    /// A segment decoded alone ends as a sentence, which the next one may take
    /// back.
    #[rstest]
    #[case::meant(&["I know that", "that.", "is true"], "I know that that is true")]
    #[case::slip(&["I think that", "that.", "we should go"], "I think that we should go")]
    #[case::phrase(&["I want I.", "want to go"], "I want to go")]
    fn a_period_the_sentence_goes_on_from_decides_nothing(
        #[case] pieces: &[&str],
        #[case] typed: &str,
    ) {
        let heard: Vec<_> = pieces
            .iter()
            .map(|piece| (HeardBoundary::GoesOn, *piece))
            .collect();
        assert_eq!(streamed_after(&heard), typed);
    }

    #[test]
    fn a_preview_drops_a_repeat_and_changes_nothing_typed() {
        let mut corrector = dropping_repeats();
        let _ = corrector.push("I know that", &HeardBoundary::Unknown);
        let _ = corrector.push("that", &HeardBoundary::GoesOn);
        assert_eq!(corrector.deferred_words(), None);
        let _ = corrector.push("is true", &HeardBoundary::GoesOn);
        assert_eq!(corrector.finish().text, "I know that that is true");
    }

    #[test]
    fn a_stream_keeps_repeats_unless_asked_and_in_other_languages() {
        let vocabulary = VocabularyMatcher::default();
        let german = SegmentCorrector::new(&vocabulary)
            .without_repeats()
            .with_language("de".parse().unwrap());
        for mut corrector in [SegmentCorrector::new(&vocabulary), german] {
            let _ = corrector.push("in in", &HeardBoundary::Unknown);
            assert_eq!(corrector.finish().text, "in in");
        }
    }

    fn assert_split_anywhere(heard: &str, typed: &str) {
        let words: Vec<&str> = heard.split(' ').collect();
        assert_eq!(streamed(&words), typed, "one word at a time");
        for cut in 1..words.len() {
            let (first, second) = (words[..cut].join(" "), words[cut..].join(" "));
            assert_eq!(streamed(&[&first, &second]), typed, "cut at {cut}");
        }
    }
}
