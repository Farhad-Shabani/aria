use std::mem;

use super::super::{DroppedWords, Language};
use crate::cancel::CancelToken;

use super::removal::{Kept, rendered, words};
use super::repeats::StreamedRepeats;
use super::{Layer, TranscriptionError};

const FILLERS: &[&str] = &[
    "um", "umm", "uh", "uhh", "uhm", "er", "erm", "ah", "ahh", "hmm", "hm", "mm", "mhm",
];

/// Drops English fillers, such as "um" and "uh".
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

#[derive(Default)]
struct WithoutHesitations {
    kept: Kept,
    dropped: bool,
    capitalize_next: bool,
}

impl WithoutHesitations {
    fn hear(&mut self, text: &str) {
        for mut word in words(text) {
            if FILLERS.contains(&squeezed(&word.core()).as_str()) {
                self.dropped = true;
                self.capitalize_next |= word.spoken().starts_with(char::is_uppercase);
                self.kept.drop(&word);
                continue;
            }
            if mem::take(&mut self.capitalize_next) {
                word.capitalize();
            }
            self.kept.push(word);
        }
    }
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
    use super::super::{Layer, Layered, RemoveHesitations, RemoveRepeats};
    use super::without_fillers;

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
