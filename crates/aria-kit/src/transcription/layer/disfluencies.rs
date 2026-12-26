use std::mem;

use super::super::{DroppedWords, Language, SentenceBoundary, ends_sentence};
use crate::cancel::CancelToken;

use super::number_words::{is_number_word, is_oh};
use super::removal::{Kept, Word, rendered, words};
use super::repeats::StreamedRepeats;
use super::{Layer, TranscriptionError};

const FILLERS: &[&str] = &[
    "um", "umm", "uh", "uhh", "uhm", "er", "erm", "ah", "ahh", "hmm", "hm", "mm", "mhm",
];

/// Drops English fillers, such as "um" and "uh". One in capitals stays,
/// as "the ER" does. So does a unit after an amount, as in "half a mm" or
/// "5 Ah", and an "mm" after a dot. For segments as they stream, use
/// [`SegmentCorrector::without_hesitations`](super::SegmentCorrector::without_hesitations),
/// which also sees an amount or dropped filler that ended the segment before.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveHesitations;

impl Layer for RemoveHesitations {
    fn apply(&self, text: &mut String, _cancel: &CancelToken) -> Result<(), TranscriptionError> {
        let mut spoken = WithoutHesitations::default();
        spoken.hear(text);
        if spoken.dropped {
            *text = rendered(&spoken.kept.words);
        }
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        language.is_english()
    }
}

pub(super) struct Cleaned {
    pub(super) text: String,
    pub(super) dropped: bool,
}

#[derive(Debug, Default)]
pub(super) struct StreamedHesitations {
    context: UnitContext,
    capitalize_next: bool,
}

impl StreamedHesitations {
    pub(super) fn record_break(&mut self) {
        self.context = UnitContext::default();
    }

    pub(super) fn remove_from(
        &mut self,
        segment: &str,
        boundary_before: SentenceBoundary,
        dropped_words: DroppedWords,
    ) -> Option<Cleaned> {
        let context = if dropped_words != DroppedWords::Nowhere {
            UnitContext::default()
        } else {
            match boundary_before {
                SentenceBoundary::GoesOn => self.context.without_closing_mark(),
                SentenceBoundary::Unknown => self.context,
                SentenceBoundary::GoesOnAfterComma
                | SentenceBoundary::Ended
                | SentenceBoundary::Marked(_) => UnitContext::default(),
            }
        };
        let mut spoken = WithoutHesitations {
            capitalize_next: self.capitalize_next,
            context,
            ..WithoutHesitations::default()
        };
        spoken.hear(segment);
        self.context = spoken.context;
        self.capitalize_next = spoken.capitalize_next;
        (spoken.dropped || spoken.capitalized).then(|| Cleaned {
            text: rendered(&spoken.kept.words),
            dropped: spoken.dropped,
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct UnitContext {
    after: Option<Preceding>,
    in_decimal: bool,
    trailing: Trailing,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Trailing {
    #[default]
    None,
    SentenceEnd,
    Other,
}

impl Trailing {
    fn of(word: &Word) -> Self {
        if ends_sentence(&word.text) {
            Self::SentenceEnd
        } else if word.ends_with_punctuation() {
            Self::Other
        } else {
            Self::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Preceding {
    Amount,
    /// "half" or "quarter", and any "of", "a", or "an" said after it.
    Fraction,
    Dot,
}

impl UnitContext {
    fn push(&mut self, word: &Word, core: &str) {
        let is_number =
            has_numeric_ends(core) || is_number_word(core) || (self.in_decimal && is_oh(core));
        *self = Self {
            after: match core {
                _ if is_number => Some(Preceding::Amount),
                "few" => Some(Preceding::Amount),
                "half" | "quarter" | "quarters" => Some(Preceding::Fraction),
                "of" | "a" | "an" if self.after == Some(Preceding::Fraction) => self.after,
                "dot" => Some(Preceding::Dot),
                _ => None,
            },
            in_decimal: if core == "point" {
                self.after == Some(Preceding::Amount)
            } else {
                self.in_decimal && is_number
            },
            trailing: Trailing::of(word),
        };
    }

    /// The last mark of a segment may only end its decode, not the sentence.
    fn without_closing_mark(self) -> Self {
        Self {
            trailing: match self.trailing {
                Trailing::SentenceEnd => Trailing::None,
                other => other,
            },
            ..self
        }
    }
}

fn has_numeric_ends(core: &str) -> bool {
    let number = core.trim_start_matches('\u{2212}');
    number.starts_with(char::is_numeric) && number.ends_with(char::is_numeric)
}

#[derive(Default)]
struct WithoutHesitations {
    kept: Kept,
    dropped: bool,
    capitalized: bool,
    capitalize_next: bool,
    context: UnitContext,
}

impl WithoutHesitations {
    fn hear(&mut self, text: &str) {
        for mut word in words(text) {
            let core = word.core();
            if self.context.trailing != Trailing::None {
                self.context = UnitContext::default();
            }
            if is_filler(&word, &core) && !self.is_unit_or_suffix(&word) {
                self.dropped = true;
                self.capitalize_next |= word.spoken().starts_with(char::is_uppercase);
                if ends_sentence(&word.text) {
                    self.context.trailing = Trailing::SentenceEnd;
                }
                self.kept.drop(&word);
                continue;
            }
            if mem::take(&mut self.capitalize_next) {
                word.capitalize();
                self.capitalized = true;
            }
            self.context.push(&word, &core);
            self.kept.push(word);
        }
    }

    fn is_unit_or_suffix(&self, word: &Word) -> bool {
        match word.spoken() {
            "mm" => {
                self.context.after.is_some()
                    || word
                        .text
                        .trim_start_matches(['(', '[', '{', '"', '\'', '`'])
                        .starts_with(".mm")
            }
            "Ah" => matches!(
                self.context.after,
                Some(Preceding::Amount | Preceding::Fraction)
            ),
            _ => false,
        }
    }
}

fn is_filler(word: &Word, core: &str) -> bool {
    FILLERS.contains(&squeezed(core).as_str()) && !word.spoken().chars().all(char::is_uppercase)
}

/// Joins the `pieces` of one English decode without the words
/// [`RemoveHesitations`] and [`RemoveRepeats`](super::RemoveRepeats) drop from
/// whole text. Each piece says where words were dropped around it. Nothing
/// repeats across those places.
pub fn without_fillers<'a>(pieces: impl IntoIterator<Item = (DroppedWords, &'a str)>) -> String {
    let mut repeats = StreamedRepeats::default();
    let mut spoken = WithoutHesitations::default();
    let mut joins = Vec::new();
    for (dropped_words, text) in pieces {
        repeats.record_dropped(dropped_words);
        if dropped_words != DroppedWords::Nowhere {
            spoken.context = UnitContext::default();
        }
        joins.push((spoken.kept.words.len(), repeats.take_join()));
        spoken.hear(text);
    }
    repeats.finish(spoken.kept.words, &joins)
}

fn squeezed(core: &str) -> String {
    let mut out = String::with_capacity(core.len());
    let mut run = 0;
    let mut last = None;
    for c in core.chars() {
        run = if last == Some(c) { run + 1 } else { 1 };
        last = Some(c);
        if run <= 2 {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use crate::cancel::CancelToken;

    use super::super::super::DroppedWords::{self, Before, Inside, Nowhere};
    use super::super::super::SentenceBoundary;
    use super::super::{Layer, Layered, RemoveHesitations, RemoveRepeats};
    use super::{StreamedHesitations, without_fillers};

    fn applied(layer: impl Layer, input: &str) -> String {
        let mut text = input.to_owned();
        layer.apply(&mut text, &CancelToken::never()).unwrap();
        text
    }

    #[test]
    fn hesitations_preserve_sentence_punctuation() {
        for (input, expected) in [
            ("Well, um. Next.", "Well. Next."),
            ("Well, uh? Next.", "Well? Next."),
        ] {
            assert_eq!(applied(RemoveHesitations, input), expected, "{input:?}");
        }
    }

    #[test]
    fn hesitations_preserve_delimiters_around_surviving_words() {
        for (input, expected) in [
            ("\"Um, hello.\"", "\"Hello.\""),
            ("(um hello)", "(hello)"),
            ("go (um uh now)", "go (now)"),
            ("go (um uh) now", "go now"),
            ("(Um) hello", "Hello"),
            ("(hello, um)", "(hello)"),
            ("[well; uh] next", "[well] next"),
            ("(um hello, uh)", "(hello)"),
            ("\"Hello. um\"", "\"Hello.\""),
        ] {
            assert_eq!(applied(RemoveHesitations, input), expected, "{input:?}");
        }
    }

    #[test]
    fn hesitations_alone_leave_nothing_and_keep_a_newline() {
        assert_eq!(applied(RemoveHesitations, "Um."), "");
        assert_eq!(applied(RemoveHesitations, "uh uh"), "");
        assert_eq!(applied(RemoveHesitations, ""), "");
        assert_eq!(
            applied(RemoveHesitations, "report.\num, by friday"),
            "report.\nby friday"
        );
    }

    #[rstest]
    #[case::digits(&["it is 5", "mm wide"], "it is 5 mm wide")]
    #[case::minus(&["it is \u{2212}5", "mm off"], "it is \u{2212}5 mm off")]
    #[case::fraction(&["it is ½", "mm wide"], "it is ½ mm wide")]
    #[case::spoken_zero(&["it is two point", "oh", "mm wide"], "it is two point oh mm wide")]
    #[case::plain_oh(&["two of them oh", "mm yes"], "two of them oh yes")]
    #[case::spoken_suffix(&["open press dot", "mm now"], "open press dot mm now")]
    #[case::written_suffix(&["open press", ".mm now"], "open press .mm now")]
    #[case::fraction_of(&["a quarter", "of a", "mm wide"], "a quarter of a mm wide")]
    #[case::fraction_an(&["half", "an", "Ah total"], "half an Ah total")]
    #[case::amp_hours(&["it is 5", "Ah in all"], "it is 5 Ah in all")]
    #[case::filler_between(&["it is 5", "uh,", "mm wide"], "it is 5 mm wide")]
    #[case::comma(&["room 5,", "mm is free"], "room 5, is free")]
    #[case::ellipsis(&["room 5...", "mm is free"], "room 5... is free")]
    #[case::decimal_period(&["version 5.5.", "mm is free"], "version 5.5. is free")]
    #[case::interrobang(&["room 5?!", "mm is free"], "room 5?! is free")]
    #[case::new_sentence(&["room 5.", "Mm. Okay"], "room 5. Okay")]
    #[case::capitalized_filler_across_segments(&["Um,", "it is 5", "mm wide"], "It is 5 mm wide")]
    fn a_unit_or_suffix_stays_after_what_it_follows_in_an_earlier_segment(
        #[case] segments: &[&str],
        #[case] typed: &str,
    ) {
        assert_eq!(streamed(segments, SentenceBoundary::GoesOn), typed);
    }

    #[test]
    fn a_boundary_decides_whether_an_mm_belongs_to_the_number_before() {
        let room = ["room 5.", "mm is free"];
        for (boundary, typed) in [
            (SentenceBoundary::GoesOn, "room 5. mm is free"),
            (SentenceBoundary::Unknown, "room 5. is free"),
            (SentenceBoundary::GoesOnAfterComma, "room 5. is free"),
            (SentenceBoundary::Ended, "room 5. is free"),
        ] {
            assert_eq!(streamed(&room, boundary), typed, "{boundary:?}");
        }
        assert_eq!(
            streamed(&["it is 5", "mm wide"], SentenceBoundary::Unknown),
            "it is 5 mm wide"
        );
        assert_eq!(
            streamed(&["Er,", "fine"], SentenceBoundary::GoesOnAfterComma),
            "Fine"
        );
    }

    fn streamed(segments: &[&str], boundary_before: SentenceBoundary) -> String {
        let mut hesitations = StreamedHesitations::default();
        let mut typed = Vec::new();
        for segment in segments {
            let text = hesitations
                .remove_from(segment, boundary_before, Nowhere)
                .map_or_else(|| (*segment).to_owned(), |cleaned| cleaned.text);
            if !text.is_empty() {
                typed.push(text.trim_end().to_owned());
            }
        }
        typed.join(" ")
    }

    #[rstest]
    #[case::word_before(&[(Nowhere, "I know"), (Before, "that that is true")], "I know that that is true")]
    #[case::word_after(&[(Nowhere, "I know that that"), (Before, "is true")], "I know that that is true")]
    #[case::phrase_before(&[(Nowhere, "yes I do I do"), (Before, "okay next")], "yes I do I do okay next")]
    #[case::phrase_before_a_splice(&[(Nowhere, "yes I do I do"), (Inside, "okay next")], "yes I do I do okay next")]
    #[case::repeat_across(&[(Nowhere, "fix the report"), (Before, "the report is is late")], "fix the report the report is late")]
    #[case::straight(&[(Nowhere, "fix the"), (Nowhere, "the report")], "fix the report")]
    #[case::spliced(&[(Inside, "fix the the report"), (Nowhere, "report is is late")], "fix the the report report is late")]
    #[case::mark(&[(Nowhere, "I like it"), (Before, "um. Then we go")], "I like it. Then we go")]
    #[case::capital(&[(Nowhere, "Um"), (Before, "send it")], "Send it")]
    #[case::only_hesitations(&[(Nowhere, "um"), (Before, "uh")], "")]
    #[case::unit_after_dropped(&[(Nowhere, "give me 5"), (Before, "mm okay")], "give me 5 okay")]
    #[case::amp_hours_after_dropped(&[(Nowhere, "give me 5"), (Before, "Ah okay")], "give me 5 Okay")]
    fn pieces_clean_as_one_text_that_repeats_nothing_across_dropped_words(
        #[case] pieces: &[(DroppedWords, &str)],
        #[case] typed: &str,
    ) {
        assert_eq!(without_fillers(pieces.iter().copied()), typed);
    }

    #[test]
    fn the_disfluency_corpus_cleans_as_expected() {
        let corpus = include_str!("../../../tests/fixtures/disfluencies.txt");
        for case in corpus.split("\n\n") {
            let mut lines = case.lines().filter(|line| !line.starts_with('#'));
            let Some(heard) = lines.next() else {
                continue;
            };
            let expected = lines.next().unwrap_or(heard);
            assert_eq!(
                applied(Layered::new(RemoveHesitations, RemoveRepeats), heard),
                expected,
                "heard {heard:?}"
            );
        }
    }
}
