//! The built-in words correction step: "four K" → `4K`.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::ops::Range;

use super::claim::{Claimed, Parts, Word};
use super::letter_words::is_spelled_letter;
use super::letters::touch;
use super::number_words::is_number_word;
use super::vocabulary::built_in::{begins_a_word, longest, opening};

/// Claims each built-in word no earlier step claimed or kept whole:
/// "watch in four K" → `watch in 4K`. It takes no word of a dictionary
/// phrase in `phrases`, nor a number a spoken symbol joins as digits:
/// "three dot five G" → `3.5 G`.
pub(super) fn claim(
    text: &str,
    phrases: &[Range<usize>],
    claimed: &mut Claimed<'_>,
    symbol_joins: impl FnOnce(&[Word<'_>]) -> Vec<Range<usize>>,
) {
    let heard = Heard::new(text, claimed.words());
    // Most text says no built-in word, so the symbols are read only once
    // one is said.
    let joined = LazyCell::new(|| symbol_joins(heard.words));
    let joins_a_number = |over: &Range<usize>| {
        let first = &heard.words[over.start].span;
        let last = &heard.words[over.end - 1].span;
        joined
            .iter()
            .any(|number| number == first || number == last)
    };
    let mut said = Vec::new();
    let mut index = 0;
    while index < heard.words.len() {
        let word = opening(heard.said_from(index)).filter(|&(count, _)| {
            let over = index..index + count;
            let span = heard.words[over.start].span.start..heard.words[over.end - 1].span.end;
            let listed = phrases
                .iter()
                .any(|phrase| phrase.start < span.end && span.start < phrase.end);
            !listed
                && !claimed.is_kept_whole(span)
                && !spells_on_beside(text, heard.words, over.clone())
                && !joins_a_number(&over)
        });
        match word {
            Some((count, word)) => {
                said.push((
                    index..index + count,
                    heard.typed(index..index + count, word),
                ));
                index += count;
            }
            None => index += 1,
        }
    }
    // Most text says no built-in word. Moving its words out and back would
    // slow every dictation.
    if said.is_empty() {
        return;
    }
    let mut said = said.into_iter().peekable();
    let mut words = claimed.take_words().into_iter().enumerate();
    while let Some((index, word)) = words.next() {
        let Some((over, typed)) = said.next_if(|(over, _)| over.start == index) else {
            claimed.push(word);
            continue;
        };
        let last = over.len().checked_sub(2).and_then(|skip| words.nth(skip));
        let end = last.map_or(word.span.end, |(_, last)| last.span.end);
        claimed.push(Word::claimed(word.span.start..end, Cow::Owned(typed)));
    }
}

/// The words from the cut on are read as heard, since more speech may
/// still change their claims. The first `typed_len` bytes of `text` are a
/// word already typed, which opens none.
pub(super) fn defer(text: &str, typed_len: usize, claimed: &mut Claimed<'_>) {
    let cut = claimed.deferred_from();
    let words: Vec<Word<'_>> = text
        .split_whitespace()
        .map(|word| {
            let start = word.as_ptr() as usize - text.as_ptr() as usize;
            Word::plain(start..start + word.len())
        })
        .collect();
    let heard = Heard::new(text, &words);
    let read = claimed.words();
    // Both lists are in order, so one pass finds each word as it was read.
    let mut at = 0;
    let mut waits = |index: usize| {
        let start = words[index].span.start;
        at += read[at..]
            .iter()
            .take_while(|word| word.span.start < start)
            .count();
        let as_read = read.get(at).filter(|word| word.span.start == start)?;
        if at > 0 && spells_on_from(text, &read[at - 1], &words[index]) {
            return None;
        }
        let last = opening(heard.said_from(index)).map(|(count, _)| index + count - 1);
        let whole = last.map(|last| words[last].span.end);
        if as_read.claim.is_some() && whole != Some(as_read.span.end) {
            return None;
        }
        let splits = whole.is_some_and(|end| end > cut);
        let goes_on = last.is_some_and(|last| {
            heard.number_may_go_on(last, cut) || heard.letter_may_spell_on(last, cut)
        });
        (splits || goes_on || heard.ends_inside_a_word(index)).then_some(start)
    };
    let start = (0..words.len())
        .skip_while(|&index| words[index].span.start < typed_len)
        .take_while(|&index| words[index].span.start < cut)
        .find_map(&mut waits);
    if let Some(start) = start {
        claimed.defer_at(start);
    }
}

struct Heard<'t, 'w, 'a> {
    text: &'t str,
    words: &'w [Word<'a>],
    /// `None` for a word an earlier step claimed: no built-in word takes it.
    parts: Vec<Option<Parts<'t>>>,
}

impl<'t, 'w, 'a> Heard<'t, 'w, 'a> {
    fn new(text: &'t str, words: &'w [Word<'a>]) -> Self {
        let parts = words
            .iter()
            .map(|word| {
                word.claim
                    .is_none()
                    .then(|| Parts::of(&text[word.span.clone()]))
            })
            .collect();
        Self { text, words, parts }
    }

    fn part(&self, index: usize) -> Option<&Parts<'t>> {
        self.parts.get(index)?.as_ref()
    }

    /// The words from `start` on that read on from each other, in small
    /// letters. One space parts two, as in a dictionary word's spoken form,
    /// so a word the dictionary lists is typed its way first.
    fn said_from(&self, start: usize) -> impl Iterator<Item = &str> {
        (start..self.words.len()).map_while(move |index| {
            let part = self.part(index)?;
            let reads_on = index == start
                || self.part(index - 1).is_some_and(|before| {
                    let between =
                        &self.text[self.words[index - 1].span.end..self.words[index].span.start];
                    before.trail.is_empty() && part.lead.is_empty() && between == " "
                });
            reads_on.then_some(part.core.as_str())
        })
    }

    fn ends_bare(&self) -> bool {
        let last = self.parts.last().and_then(Option::as_ref);
        last.is_some_and(|last| last.trail.is_empty())
    }

    fn ends_inside_a_word(&self, start: usize) -> bool {
        // A run longer than any built-in word can't end inside one.
        if self.words.len() - start >= longest() || !self.ends_bare() {
            return false;
        }
        let said: Vec<&str> = self.said_from(start).collect();
        start + said.len() == self.words.len() && begins_a_word(&said)
    }

    /// A unit may still follow the number at `last` at the text's bare
    /// end: "dollars" after "MP 4". Before the cut, a deferred symbol may
    /// join it to a number: "MP 3 dot 5".
    fn number_may_go_on(&self, last: usize, cut: usize) -> bool {
        let is_number = self.part(last).is_some_and(|part| {
            part.core.starts_with(|c: char| c.is_ascii_digit()) || is_number_word(&part.core)
        });
        let ends_the_text = last + 1 == self.words.len() && self.ends_bare();
        let ends_at_the_cut = self
            .words
            .get(last + 1)
            .is_some_and(|next| next.span.start >= cut);
        is_number && (ends_the_text || ends_at_the_cut)
    }

    /// More speech may say a capital that spells on from the one at `last`:
    /// "three D" before "N S". One deferred right after the cut counts too.
    fn letter_may_spell_on(&self, last: usize, cut: usize) -> bool {
        let letter = &self.words[last];
        match self.words.get(last + 1) {
            None => self.ends_bare() && is_spelled_letter(letter.typed(self.text)),
            Some(after) => after.span.start >= cut && spells_on_from(self.text, after, letter),
        }
    }

    fn typed(&self, over: Range<usize>, word: &str) -> String {
        let lead = self.part(over.start).map_or("", |part| part.lead);
        let trail = self.part(over.end - 1).map_or("", |part| part.trail);
        format!("{lead}{word}{trail}")
    }
}

/// Whether a capital beside the words at `over` spells on with them, so
/// they say no word alone: "P" before "E two E" in "J P E two E".
pub(super) fn spells_on_beside(text: &str, words: &[Word<'_>], over: Range<usize>) -> bool {
    let (first, last) = (over.start, over.end - 1);
    let before = first > 0 && spells_on_from(text, &words[first - 1], &words[first]);
    let after = words
        .get(last + 1)
        .is_some_and(|after| spells_on_from(text, after, &words[last]));
    before || after
}

fn spells_on_from(text: &str, beside: &Word<'_>, edge: &Word<'_>) -> bool {
    let (before, after) = match beside.span.start < edge.span.start {
        true => (beside, edge),
        false => (edge, beside),
    };
    let letter = beside
        .typed(text)
        .trim_matches(|c: char| !c.is_alphanumeric());
    touch(text, before, after) && is_spelled_letter(letter)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::correction::Preceding;
    use super::super::corrector::tests::listing;
    use super::super::deferred::DeferredWords;
    use super::super::{VocabularyMatcher, Writing};

    fn written(heard: &str, vocabulary: &VocabularyMatcher) -> String {
        vocabulary
            .correct_spoken(heard, Writing::Commands)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::number_first("watch in four K", "watch in 4K")]
    #[case::letters_first("an MP three file", "an MP3 file")]
    #[case::digit_inside("an E two E test", "an E2E test")]
    #[case::after_a_slash_and_a_word_ending_in_a_digit(
        "save clip2 forward slash four K dot mov",
        "save clip2/4K.mov"
    )]
    #[case::before_a_comma_and_a_symbol(
        "the file is MP three, hyphen two",
        "the file is MP3, hyphen two"
    )]
    #[case::before_a_word_of_one_letter("four K I think", "4K I think")]
    #[case::after_a_capital("T four K", "T 4K")]
    #[case::before_a_number("watch four K nine times", "watch 4K nine times")]
    fn a_built_in_word_types_from_its_spoken_form(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(written(heard, &VocabularyMatcher::default()), typed);
    }

    #[test]
    fn the_dictionary_spelling_wins_over_a_built_in_word() {
        let vocabulary = listing(&["4k"]);
        assert_eq!(written("watch in four K", &vocabulary), "watch in 4k");
    }

    #[test]
    fn words_more_than_a_space_apart_say_no_built_in_word() {
        let heard = "watch in four  K";
        assert_eq!(written(heard, &VocabularyMatcher::default()), heard);
    }

    #[rstest]
    #[case::after_a_number("I make sixty eight K a year", "I make 68 K a year")]
    #[case::after_a_hyphen("I make sixty-eight K a year", "I make 68 K a year")]
    #[case::after_an_oh("two point oh oh five G now", "2.005 G now")]
    #[case::after_a_bracket("(sixty eight K)", "(68 K)")]
    #[case::after_a_number_with_and("one hundred and five G now", "105 G now")]
    #[case::after_a_spelled_letter("the J P E two E", "the J P E two E")]
    #[case::after_a_decimal_said_with_dot(
        "the reading is three dot five G",
        "the reading is 3.5 G"
    )]
    #[case::after_a_name_and_a_dot("V three dot five G", "v3.5 G")]
    fn a_built_in_word_never_opens_inside_a_run(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(written(heard, &VocabularyMatcher::default()), typed);
    }

    #[rstest]
    #[case::before_a_number_word("the MP three hundred letters", "the MP 300 letters")]
    #[case::before_a_hyphened_number("MP three-hundred letters", "MP 300 letters")]
    #[case::before_a_unit("pay the MP four dollars", "pay the MP $4")]
    #[case::before_an_acronym("add three D N S records", "add three DNS records")]
    #[case::before_an_acronym_with_an_i("add three D I Y kits", "add three DIY kits")]
    #[case::before_a_spelled_letter("E two E F", "E two E F")]
    #[case::before_a_hyphened_word("buy three D-cell batteries", "buy three D-cell batteries")]
    #[case::before_a_unit_sign_said_apart("give the MP 4 % more", "give the MP 4 % more")]
    #[case::before_a_unit_sign_after_a_number_word(
        "give the MP three % more",
        "give the MP three % more"
    )]
    #[case::before_a_unit_after_digits("pay the MP 4 dollars", "pay the MP 4 dollars")]
    #[case::before_a_unit_sign("the MP 4% raise", "the MP 4% raise")]
    #[case::before_a_scale_after_digits("the MP 4 million budget", "the MP 4 million budget")]
    #[case::before_a_meridiem_after_digits("meet the MP 3 PM", "meet the MP 3 PM")]
    #[case::before_a_lowercase_meridiem("the MP three am tomorrow", "the MP three am tomorrow")]
    #[case::before_a_decimal_said_with_dot("the MP 3 dot 5", "the MP 3.5")]
    fn a_built_in_word_never_ends_inside_a_run(#[case] heard: &str, #[case] typed: &str) {
        assert_eq!(written(heard, &VocabularyMatcher::default()), typed);
    }

    #[rstest]
    #[case::number_first("four K", "say four K now")]
    #[case::capital_first("E two E", "say E two E now")]
    #[case::inside_a_longer_phrase("Studio Four K", "say Studio Four K now")]
    #[case::beside_a_mark_of_the_phrase("Studio Four K, Inc.", "say Studio Four K, Inc. now")]
    #[case::across_the_end_of_a_phrase("Grid MP four", "see Grid MP four K settings")]
    #[case::across_the_end_of_a_phrase_that_says_none("Grid Four", "see Grid Four K settings")]
    fn a_phrase_the_dictionary_lists_as_written_stays_as_said(
        #[case] listed: &str,
        #[case] heard: &str,
    ) {
        assert_eq!(written(heard, &listing(&[listed])), heard);
    }

    #[rstest]
    #[case::written_digit("meet at 2")]
    #[case::after_a_dot_once_a_number_took_its_word("foo dot MP three hundred results")]
    #[case::last_of_spelled_letters("use N P M")]
    fn a_segment_end_no_built_in_word_can_take_types_at_once(#[case] text: &str) {
        let mut words = DeferredWords::default();
        let unheld = words.hold(
            text,
            None,
            |_| Preceding::Start,
            &VocabularyMatcher::default(),
            Writing::Commands,
        );
        assert_eq!(unheld.text, text);
    }

    #[test]
    fn a_digit_after_a_typed_capital_types_at_once() {
        let mut words = DeferredWords::default();
        let unheld = words.hold(
            "2",
            None,
            |_| Preceding::Text("E"),
            &VocabularyMatcher::default(),
            Writing::Commands,
        );
        assert_eq!(unheld.text, "2");
    }
}
