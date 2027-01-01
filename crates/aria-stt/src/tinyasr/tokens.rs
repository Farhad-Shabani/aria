//! `tokens.txt`: what each joiner output says. The line number, from zero, is
//! the output, and the line holds the token the decoder reads for it, a tab, and
//! its text. Token 0 is blank. An unknown word reads as blank too.

use std::path::Path;

use aria_kit::backend::ModelError;
use aria_kit::transcription::{Hypothesis, TimedWord, word_timings};

use super::beam::Written;
use super::graphs::BLANK;

pub(super) const TOKENS_FILE: &str = "tokens.txt";

/// SentencePiece's mark for the space before a word.
const WORD_START: char = '\u{2581}';
/// One encoder frame: 40 ms.
const FRAME_SECONDS: f32 = 0.04;
/// A token ends where the next one starts, or after this many frames. The
/// joiner's durations pace the search and are not kept as word times.
const HELD_FRAMES: usize = 6;

pub(super) struct Tokens {
    ids: Vec<i64>,
    text: Vec<String>,
}

impl Tokens {
    pub(super) fn load(directory: &Path) -> Result<Self, ModelError> {
        let path = directory.join(TOKENS_FILE);
        let lines = std::fs::read_to_string(&path).map_err(|source| ModelError::Unreadable {
            path: path.clone(),
            source,
        })?;
        Self::parse(&lines).ok_or_else(|| ModelError::Malformed {
            path,
            source: "expected a token id, a tab, and text on every line, with a line for blank"
                .into(),
        })
    }

    fn parse(lines: &str) -> Option<Self> {
        let mut tokens = Self {
            ids: Vec::new(),
            text: Vec::new(),
        };
        for line in lines.lines() {
            let (id, text) = line.split_once('\t')?;
            tokens.ids.push(id.parse().ok()?);
            tokens.text.push(text.to_owned());
        }
        tokens.ids.contains(&BLANK).then_some(tokens)
    }

    pub(super) fn ids(&self) -> &[i64] {
        &self.ids
    }

    /// The words of a window this long.
    pub(super) fn read(&self, written: &[Written], window_seconds: f32) -> Hypothesis {
        let text: String = written
            .iter()
            .map(|token| self.text[token.output].as_str())
            .collect();
        let words = word_timings(written.iter().enumerate().map(|(at, token)| {
            let held = token.frame + HELD_FRAMES;
            let end = written
                .get(at + 1)
                .map_or(held, |next| held.min(next.frame));
            let span = TimedWord {
                start: token.frame as f32 * FRAME_SECONDS,
                end: (end as f32 * FRAME_SECONDS).min(window_seconds),
            };
            (self.text[token.output].as_str(), span)
        }));
        Hypothesis::with_words(text.replace(WORD_START, " ").trim().to_owned(), words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_join_into_words_timed_by_their_frames() {
        let tokens = Tokens::parse("0\t\n7\t▁می\u{200c}\n9\tروم\n12\t؟\n15\t▁نه").unwrap();
        let written =
            [(1, 2), (2, 5), (3, 9), (4, 20)].map(|(output, frame)| Written { output, frame });

        let heard = tokens.read(&written, 1.0);

        assert_eq!(heard.as_str(), "می\u{200c}روم؟ نه");
        let frames: Vec<f32> = heard
            .words()
            .iter()
            .map(|word| (word.start / FRAME_SECONDS).round())
            .collect();
        assert_eq!(frames, [2.0, 20.0]);
    }

    #[test]
    fn a_token_lasts_until_the_next_one_or_its_limit() {
        let tokens = Tokens::parse("0\t\n1\t▁one\n2\t▁two").unwrap();
        let written = [(1, 2), (2, 5), (1, 40)].map(|(output, frame)| Written { output, frame });

        let heard = tokens.read(&written, 41.0 * FRAME_SECONDS);

        let ends: Vec<f32> = heard
            .words()
            .iter()
            .map(|word| (word.end / FRAME_SECONDS).round())
            .collect();
        assert_eq!(ends, [5.0, (5 + HELD_FRAMES) as f32, 41.0]);
    }

    #[test]
    fn a_line_without_an_id_is_refused() {
        assert!(Tokens::parse("0\t\nword").is_none());
        assert!(Tokens::parse("").is_none());
    }

    #[test]
    fn a_file_without_blank_is_refused() {
        assert!(Tokens::parse("5\t▁one\n7\t▁two").is_none());
    }
}
