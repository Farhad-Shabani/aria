use super::super::Language;
use crate::cancel::CancelToken;

use super::letter_words::{is_capital, is_spelled_letter};
use super::symbol_words::leading_name;
use super::{Layer, TranscriptionError};

const FILLERS: &[&str] = &[
    "um", "umm", "uh", "uhh", "uhm", "er", "erm", "ah", "ahh", "hmm", "hm", "mm", "mhm",
];

/// Drops English fillers, such as "um" and "uh".
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveHesitations;

impl Layer for RemoveHesitations {
    fn apply(&self, text: &mut String, _cancel: &CancelToken) -> Result<(), TranscriptionError> {
        remove_words(text, DroppedCapital::Carry, |_, word, _| {
            FILLERS.contains(&squeezed(&word.core()).as_str())
        });
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        language.is_english()
    }
}

/// Drops the second of two identical spoken words in a row, even valid
/// English such as "had had". Punctuation between them keeps both, as in
/// "very, very good". A symbol's name said twice stays, as "backslash
/// backslash" for `\\`.
///
/// Apply it after [`RemoveHesitations`]. A filler between two copies, as in
/// "the um the", hides the repeat.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoveRepeats;

impl Layer for RemoveRepeats {
    fn apply(&self, text: &mut String, _cancel: &CancelToken) -> Result<(), TranscriptionError> {
        remove_words(text, DroppedCapital::Discard, |kept, word, next| {
            let previous = kept.last();
            let core = word.core();
            is_spoken(&core)
                && !names_a_run_twice(&core)
                && !is_spelled_letter(word.spoken())
                // A letter that is also a word stays beside spelled letters:
                // "O O P", "A S C I I".
                && !(is_capital(word.spoken())
                    && [kept.iter().nth_back(1), next]
                        .into_iter()
                        .flatten()
                        .any(|beside| is_spelled_letter(beside.spoken())))
                && previous.is_some_and(|previous| {
                    !previous.ends_with_punctuation() && previous.core() == core
                })
        });
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        language.is_english()
    }
}

/// Whether `word` said twice names a listed run, as "dot dot" names `..`.
fn names_a_run_twice(word: &str) -> bool {
    leading_name([word, word].into_iter()).is_some_and(|name| name.word_count == 2)
}

/// Whether a dropped capitalized word passes its capital to the word after
/// it. A filler does; a repeat leaves its first copy capitalized.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DroppedCapital {
    Carry,
    Discard,
}

fn remove_words(
    text: &mut String,
    capital: DroppedCapital,
    should_drop: impl Fn(&[Word], &Word, Option<&Word>) -> bool,
) {
    let mut kept: Vec<Word> = Vec::new();
    let mut opening = String::new();
    let mut capitalize_next = false;
    let mut dropped = false;
    let mut words = words(text).into_iter().peekable();
    while let Some(mut word) = words.next() {
        if !should_drop(&kept, &word, words.peek()) {
            if capitalize_next {
                word.capitalize();
                capitalize_next = false;
            }
            word.text.insert_str(0, &opening);
            opening.clear();
            kept.push(word);
            continue;
        }
        dropped = true;
        let spoken = word.spoken();
        capitalize_next |=
            capital == DroppedCapital::Carry && spoken.starts_with(char::is_uppercase);
        let start = word.text.len()
            - word
                .text
                .trim_start_matches(|c: char| c.is_ascii_punctuation())
                .len();
        let end = word
            .text
            .trim_end_matches(|c: char| c.is_ascii_punctuation())
            .len();
        opening.extend(
            word.text[..start]
                .chars()
                .filter(|c| matches!(c, '(' | '[' | '{' | '\"' | '\'')),
        );
        let mut punctuation = String::new();
        for character in word.text[end..].chars() {
            if matches!(
                (opening.chars().next_back(), character),
                (Some('('), ')')
                    | (Some('['), ']')
                    | (Some('{'), '}')
                    | (Some('\"'), '\"')
                    | (Some('\''), '\'')
            ) {
                opening.pop();
            } else {
                punctuation.push(character);
            }
        }
        if let Some(last) = kept.last_mut() {
            last.absorb(&punctuation, &word.trailing_space);
        }
    }
    if !dropped {
        return;
    }
    *text = kept.iter().map(Word::render).collect();
}

struct Word {
    text: String,
    trailing_space: String,
}

impl Word {
    fn spoken(&self) -> &str {
        self.text.trim_matches(|c: char| c.is_ascii_punctuation())
    }

    fn core(&self) -> String {
        self.text
            .trim_matches(|c: char| c.is_ascii_punctuation())
            .to_lowercase()
    }

    fn ends_with_punctuation(&self) -> bool {
        self.text.ends_with(|c: char| c.is_ascii_punctuation())
    }

    fn capitalize(&mut self) {
        let start = self.text.len()
            - self
                .text
                .trim_start_matches(|c: char| c.is_ascii_punctuation())
                .len();
        let mut chars = self.text[start..].chars();
        if let Some(first) = chars.next() {
            self.text.replace_range(
                start..start + first.len_utf8(),
                &first.to_uppercase().to_string(),
            );
        }
    }

    fn absorb(&mut self, punctuation: &str, trailing_space: &str) {
        if punctuation.contains(['.', '!', '?', ')', ']', '}', '"', '\'']) {
            self.text
                .truncate(self.text.trim_end_matches([',', ';', ':']).len());
        }
        if !self.ends_with_punctuation() {
            self.text.push_str(punctuation);
        } else {
            self.text.extend(
                punctuation
                    .chars()
                    .filter(|c| matches!(c, ')' | ']' | '}' | '"' | '\'')),
            );
        }
        if !self.trailing_space.contains('\n') {
            trailing_space.clone_into(&mut self.trailing_space);
        }
    }

    fn render(&self) -> String {
        format!("{}{}", self.text, self.trailing_space)
    }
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

fn is_spoken(core: &str) -> bool {
    !core.is_empty() && core.chars().all(|c| c.is_alphabetic() || c == '\'')
}

fn words(text: &str) -> Vec<Word> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (word, after) = rest.split_at(end);
        let space_end = after
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(after.len());
        let (space, next) = after.split_at(space_end);
        words.push(Word {
            text: word.to_owned(),
            trailing_space: space.to_owned(),
        });
        rest = next;
    }
    words
}

#[cfg(test)]
mod tests {
    use crate::cancel::CancelToken;

    use super::super::{Layer, Layered, RemoveHesitations, RemoveRepeats};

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

    #[test]
    fn a_letter_spelled_twice_stays() {
        for input in [
            "H T T P S",
            "S S H now",
            "A P P I",
            "B B",
            "O O P",
            "A A P I",
        ] {
            assert_eq!(applied(RemoveRepeats, input), input, "{input:?}");
        }
        assert_eq!(applied(RemoveRepeats, "I I think"), "I think");
        assert_eq!(applied(RemoveRepeats, "I I I think"), "I think");
        assert_eq!(applied(RemoveRepeats, "use A S C I I."), "use A S C I I.");
        assert_eq!(applied(RemoveRepeats, "plan A I I think"), "plan A I think");
    }

    #[test]
    fn a_repeated_symbol_word_stays() {
        assert_eq!(
            applied(RemoveRepeats, "Backslash backslash conf"),
            "Backslash backslash conf"
        );
    }

    #[test]
    fn repeats_drop_the_second_of_two_identical_words() {
        for (input, expected) in [
            ("The the report", "The report"),
            ("the The report", "the report"),
            ("so so so", "so"),
            ("the the, report", "the, report"),
            ("the (the report)", "the (report)"),
            ("ok (ok) go", "ok go"),
            ("", ""),
        ] {
            assert_eq!(applied(RemoveRepeats, input), expected, "{input:?}");
        }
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
