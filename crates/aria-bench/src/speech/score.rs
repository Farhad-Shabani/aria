use std::ops::Range;

use aria_bench_driver::Outcome;
use aria_testkit::artifact::{ArtifactError, fingerprint_value};

use super::corpus::VocabularyInputs;
use crate::word_errors::{
    self, Alignment, Edit, Pairing, PathStep, align_compounds, cheapest_path, words_in,
};

pub(super) fn fingerprint() -> Result<String, ArtifactError> {
    fingerprint_value(&(
        word_errors::fingerprint()?,
        include_str!(concat!(env!("OUT_DIR"), "/speech-score.tokens")),
        // Dictionary parsing determines which names count toward the score.
        include_str!(concat!(env!("OUT_DIR"), "/dictionary.tokens")),
    ))
}

pub(super) fn project_name(file_name: &str) -> Option<&str> {
    (!file_name.starts_with('.')).then_some(file_name)
}

pub(super) fn name_list(project: Vec<String>, dictionary: Vec<String>) -> Vec<String> {
    let mut names = project;
    names.extend(dictionary);
    names.sort();
    names.dedup();
    names
}

pub(super) struct Scores {
    pub(super) spoken: SpokenErrors,
    pub(super) written: Option<WrittenErrors>,
    pub(super) names: Option<NameHits>,
}

pub(super) fn score(
    language: &str,
    spoken: &str,
    written: Option<&str>,
    vocabulary: &VocabularyInputs,
    outcome: &Outcome,
    text: &str,
) -> Scores {
    let text = match outcome {
        Outcome::Failed(_) => "",
        Outcome::Heard | Outcome::NoSpeech => text,
    };
    let (written, names) = written
        .map(|written| score_written(written, vocabulary, text))
        .unzip();
    Scores {
        spoken: spoken_errors(language, spoken, text),
        written,
        names: names.flatten(),
    }
}

/// Name scoring requires vocabulary files.
pub(crate) fn score_written(
    written: &str,
    vocabulary: &VocabularyInputs,
    text: &str,
) -> (WrittenErrors, Option<NameHits>) {
    (
        written_errors(written, text),
        vocabulary
            .has_files()
            .then(|| name_hits(vocabulary.names(), written, text)),
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SpokenErrors {
    pub words: Alignment,
    pub reference_words: usize,
}

fn spoken_errors(language: &str, reference: &str, text: &str) -> SpokenErrors {
    let reference = words_in(language, reference);
    SpokenErrors {
        words: align_compounds(&reference, &words_in(language, text)),
        reference_words: reference.len(),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WrittenErrors {
    pub words: Alignment,
    pub reference_words: usize,
    pub punctuation: Alignment,
    pub reference_marks: usize,
    pub case: usize,
}

/// A stray sentence ending can cost punctuation and case errors without changing the
/// word count.
fn written_errors(reference: &str, text: &str) -> WrittenErrors {
    let reference = written_tokens(reference);
    let text = written_tokens(text);
    let path = cheapest_path(reference.len(), text.len(), |row, column| {
        reference[row].pairing(&text[column])
    });
    let reference_marks = reference.iter().filter(|token| token.is_mark()).count();
    let mut errors = WrittenErrors {
        reference_words: reference.len() - reference_marks,
        reference_marks,
        ..WrittenErrors::default()
    };
    for PathStep { edit, row, column } in path {
        let token = if edit == Edit::Insertion {
            &text[column - 1]
        } else {
            &reference[row - 1]
        };
        if edit == Edit::Correct && reference[row - 1] != text[column - 1] {
            errors.case += 1;
        }
        let counts = if token.is_mark() {
            &mut errors.punctuation
        } else {
            &mut errors.words
        };
        counts.count(edit);
    }
    errors
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Written<'a> {
    Word { typed: &'a str, folded: String },
    Mark(char),
}

impl<'a> Written<'a> {
    fn word(typed: &'a str) -> Self {
        Self::Word {
            typed,
            folded: typed.to_lowercase(),
        }
    }

    fn pairing(&self, other: &Self) -> Pairing {
        match (self, other) {
            (Self::Word { folded, .. }, Self::Word { folded: other, .. }) if folded == other => {
                Pairing::Equal
            }
            (Self::Mark(mark), Self::Mark(other)) if mark == other => Pairing::Equal,
            (Self::Word { .. }, Self::Word { .. }) | (Self::Mark(_), Self::Mark(_)) => {
                Pairing::Unequal
            }
            (Self::Word { .. }, Self::Mark(_)) | (Self::Mark(_), Self::Word { .. }) => {
                Pairing::Apart
            }
        }
    }

    fn is_mark(&self) -> bool {
        matches!(self, Self::Mark(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WrittenReferenceError {
    #[error("it holds `{0}`, a mark the written score drops")]
    UnscoredMark(char),
    #[error("it does not end with `.`, `?`, `؟`, or `!`")]
    Unended,
}

/// Written references must end a sentence. Punctuation inside words stays part of the
/// word.
pub(super) fn validate_written(reference: &str) -> Result<(), WrittenReferenceError> {
    let mut ended = false;
    for piece in reference.split_whitespace() {
        let (word, trailing) = split_word(piece);
        let leading = &piece[..piece.len() - word.len() - trailing.len()];
        if let Some(mark) = leading
            .chars()
            .chain(trailing.chars())
            .find(|character| scored_mark(*character).is_none())
        {
            return Err(WrittenReferenceError::UnscoredMark(mark));
        }
        // An initialism can end a sentence without a second period.
        ended = !trailing.is_empty() || word.ends_with('.');
    }
    if !ended {
        return Err(WrittenReferenceError::Unended);
    }
    Ok(())
}

fn scored_mark(character: char) -> Option<char> {
    match character {
        '.' | '!' | '…' => Some('.'),
        '?' | '؟' => Some('?'),
        _ => None,
    }
}

fn written_tokens(text: &str) -> Vec<Written<'_>> {
    let mut tokens = Vec::new();
    for piece in text.split_whitespace() {
        let (word, trailing) = split_word(piece);
        if !word.is_empty() {
            tokens.push(Written::word(word));
        }
        // "..." and "?!" end one sentence, so a run is one mark.
        if !matches!(tokens.last(), Some(Written::Mark(_)))
            && let Some(mark) = trailing.chars().find_map(scored_mark)
        {
            tokens.push(Written::Mark(mark));
        }
    }
    tokens
}

fn split_word(piece: &str) -> (&str, &str) {
    let prose = |c| {
        matches!(
            c,
            ',' | ';' | ':' | '"' | '\'' | '“' | '”' | '‘' | '’' | '،' | '؛' | '«' | '»'
        )
    };
    let body = piece.trim_end_matches(|c| prose(c) || scored_mark(c).is_some());
    let word = body.trim_start_matches(prose);
    let start = body.len() - word.len();
    let mut end = body.len();
    if is_initialism(word) && piece[end..].starts_with('.') {
        end += 1;
    }
    (&piece[start..end], &piece[end..])
}

fn is_initialism(word: &str) -> bool {
    let mut letters = 0;
    for part in word.split('.') {
        let mut characters = part.chars();
        match (characters.next(), characters.next()) {
            (Some(letter), None) if letter.is_alphabetic() => letters += 1,
            _ => return false,
        }
    }
    letters >= 2
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NameHits {
    pub expected: usize,
    pub found: usize,
}

fn name_hits(names: &[String], written: &str, text: &str) -> NameHits {
    let mut hits = NameHits::default();
    for name in names.iter().filter(|name| holds(written, name, names)) {
        hits.expected += 1;
        if holds(text, name, names) {
            hits.found += 1;
        }
    }
    hits
}

fn holds(text: &str, name: &str, names: &[String]) -> bool {
    occurrences(text, name).any(|found| {
        !names
            .iter()
            .filter(|other| other.len() > name.len())
            .flat_map(|other| occurrences(text, other))
            .any(|outer| outer.start <= found.start && found.end <= outer.end)
    })
}

fn occurrences<'a>(text: &'a str, name: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
    text.match_indices(name)
        .filter(move |_| !name.is_empty())
        .map(move |(start, _)| start..start + name.len())
        .filter(move |found| {
            let before = text[..found.start].chars().next_back();
            let after = text[found.end..].chars().next();
            !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_entry_counts_as_all_deletions_whatever_it_kept() {
        let scores = score(
            "en",
            "words of b",
            Some("Words of b."),
            &VocabularyInputs::default(),
            &Outcome::Failed("decode".to_owned()),
            "words of b",
        );

        assert_eq!(scores.spoken.words.deletions, 3);
        assert_eq!(scores.spoken.reference_words, 3);
        let written = scores.written.unwrap();
        assert_eq!(
            (written.words.deletions, written.punctuation.deletions),
            (3, 1)
        );
    }

    #[test]
    fn a_written_reference_without_vocabulary_inputs_has_no_name_score() {
        let scores = score(
            "en",
            "open the file",
            Some("Open the file."),
            &VocabularyInputs::default(),
            &Outcome::Heard,
            "Open the file.",
        );

        assert_eq!(scores.names, None);
    }

    #[test]
    fn hidden_project_entries_name_nothing_and_names_appear_once() {
        assert_eq!(project_name(".DS_Store"), None);
        assert_eq!(project_name("Cargo.toml"), Some("Cargo.toml"));
        assert_eq!(
            name_list(
                vec!["aria-kit".to_owned(), "Cargo.toml".to_owned()],
                vec!["aria-kit".to_owned(), "Adzviser".to_owned()],
            ),
            ["Adzviser", "Cargo.toml", "aria-kit"]
        );
    }

    #[test]
    fn compounds_match_in_either_direction_and_keep_the_spoken_word_count() {
        let separate = "read the white paper";
        let joined = "read the whitepaper";
        let merged = spoken_errors("en", separate, joined);
        let split = spoken_errors("en", joined, separate);

        assert_eq!(merged.words, Alignment::default());
        assert_eq!(split.words, Alignment::default());
        assert_eq!(merged.reference_words, 4);
    }

    #[test]
    fn words_that_match_apart_are_not_merged_into_a_compound() {
        let errors = spoken_errors("en", "white paper whitepaper", "white paper");

        assert_eq!(
            errors.words,
            Alignment {
                deletions: 1,
                ..Alignment::default()
            }
        );
    }

    #[test]
    fn tied_matches_keep_the_last_reference_word_for_case_scoring() {
        let errors = written_errors("A a.", "a.");
        assert_eq!(errors.words.deletions, 1);
        assert_eq!(errors.case, 0);
    }

    #[test]
    fn a_word_never_stands_for_a_mark() {
        let missed_period = written_errors("Done. Next", "Done and next");
        let stray_period = written_errors("Done and next", "Done. Next");

        assert_eq!(missed_period.words.insertions, 1);
        assert_eq!(missed_period.punctuation.deletions, 1);
        assert_eq!(stray_period.words.deletions, 1);
        assert_eq!(stray_period.punctuation.insertions, 1);
    }

    #[test]
    fn written_words_are_substituted_and_deleted_apart_from_marks() {
        let errors = written_errors("Ship the build today.", "Ship a build.");

        assert_eq!(
            errors.words,
            Alignment {
                substitutions: 1,
                deletions: 1,
                insertions: 0,
            }
        );
        assert_eq!(errors.punctuation, Alignment::default());
    }

    #[test]
    fn written_words_keep_signs_units_and_path_delimiters() {
        for (reference, changed) in [
            ("docs/index.", "/docs/index."),
            ("docs/index.", "docs/index/."),
            ("env.", ".env."),
            ("15.", "-15."),
            ("15.", "$15."),
            ("15.", "15%."),
        ] {
            let errors = written_errors(reference, changed);
            assert_eq!(errors.words.substitutions, 1, "{changed}");
            assert_eq!(errors.punctuation, Alignment::default());
            assert_eq!(validate_written(changed), Ok(()));
        }
    }

    #[test]
    fn a_persian_question_mark_matches_an_ascii_question_mark_but_cannot_be_omitted() {
        let matched = written_errors("سلام خوبی؟", "«سلام»، خوبی?");
        let missing = written_errors("سلام خوبی؟", "«سلام»، خوبی");

        assert_eq!(matched.reference_marks, 1);
        assert_eq!(matched.words, Alignment::default());
        assert_eq!(matched.punctuation, Alignment::default());
        assert_eq!(missing.words, Alignment::default());
        assert_eq!(missing.punctuation.deletions, 1);
    }

    #[test]
    fn a_mark_standing_alone_is_scored() {
        let errors = written_errors("Is it ?", "Is it?");

        assert_eq!(errors.reference_marks, 1);
        assert_eq!(errors.punctuation, Alignment::default());
    }

    #[test]
    fn an_initialism_ends_no_sentence_and_an_ellipsis_is_a_period() {
        let initialism = written_errors("The U.S. team won", "The U.S. team won");
        let ellipsis = written_errors("Wait…", "Wait...");

        assert_eq!(initialism.reference_marks, 0);
        assert_eq!(ellipsis.reference_marks, 1);
        assert_eq!(ellipsis.punctuation, Alignment::default());
    }

    #[test]
    fn a_name_inside_a_longer_listed_name_does_not_count() {
        let names = ["aria".to_owned(), "aria-kit".to_owned()];

        let hits = name_hits(&names, "Open aria-kit now.", "open aria-kit now");

        assert_eq!(
            hits,
            NameHits {
                expected: 1,
                found: 1
            }
        );
    }

    #[test]
    fn a_stray_period_costs_one_mark_and_one_capital_not_two_words() {
        let errors = written_errors("He knows them both well.", "He knows them. Both well.");

        assert_eq!(errors.words, Alignment::default());
        assert_eq!(errors.punctuation.insertions, 1);
        assert_eq!(errors.case, 1);
        assert_eq!((errors.reference_words, errors.reference_marks), (5, 1));
    }

    #[test]
    fn commas_are_not_scored_and_an_exclamation_counts_as_a_period() {
        let errors = written_errors("Yes, run it!", "Yes run it.");

        assert_eq!(
            errors,
            WrittenErrors {
                reference_words: 3,
                reference_marks: 1,
                ..WrittenErrors::default()
            }
        );
    }

    #[test]
    fn a_name_counts_only_where_the_written_reference_holds_it() {
        let names = [
            "aria-kit".to_owned(),
            "Cargo.toml".to_owned(),
            "absent".to_owned(),
        ];

        let hits = name_hits(
            &names,
            "Open aria-kit and Cargo.toml.",
            "open aria-kit and cargo.toml",
        );

        assert_eq!(
            hits,
            NameHits {
                expected: 2,
                found: 1
            }
        );
    }

    #[test]
    fn a_written_reference_holds_only_scored_marks_and_ends_with_one() {
        assert_eq!(
            validate_written("Open aria-kit, then U.S. files?"),
            Err(WrittenReferenceError::UnscoredMark(','))
        );
        assert_eq!(
            validate_written("It's \"done\"."),
            Err(WrittenReferenceError::UnscoredMark('"'))
        );
        assert_eq!(
            validate_written("Open aria-kit"),
            Err(WrittenReferenceError::Unended)
        );
        assert_eq!(validate_written("Don't open the U.S. files!"), Ok(()));
        assert_eq!(validate_written("خوبی؟"), Ok(()));
        assert_eq!(
            validate_written("سلام، خوبی؟"),
            Err(WrittenReferenceError::UnscoredMark('،'))
        );
        assert_eq!(validate_written("Is it done? Yes."), Ok(()));
        assert_eq!(validate_written("Ship it to the U.S."), Ok(()));
    }
}
