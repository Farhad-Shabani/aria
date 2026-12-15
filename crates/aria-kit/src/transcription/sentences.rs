//! Sentence endings across streamed segments.

use super::spacing::{Attachment, Ending, Lead, Spacing, unspaced_script};

/// Holds back the mark that ends a streamed segment until the next one
/// shows whether the sentence went on.
///
/// A segment decoded alone ends as a sentence, so a pause mid-sentence
/// types "should. While it". The next decode hears the words before that
/// pause, and [`TranscriptSegment::boundary_before`] carries its reading.
/// That reading also brings a mark the recognizer wrote only after the word
/// before it was typed. Type [`SentenceEnds::punctuate`] per segment, then
/// [`SentenceEnds::finish`] when nothing follows.
///
/// ```
/// use aria_kit::transcription::{Attachment, Ending, SentenceBoundary, SentenceEnds};
///
/// let mut sentences = SentenceEnds::default();
/// let auto = Attachment::Auto;
/// let first = sentences.punctuate("I think we should.", auto, None);
/// assert_eq!(first.text, "I think we should");
/// assert_eq!(first.spacing.ending, Ending::MarkDeferred);
/// let goes_on = sentences.punctuate("ship it", auto, Some(SentenceBoundary::GoesOn));
/// assert_eq!(goes_on.text, "ship it");
/// let late = sentences.punctuate("Then rest.", auto, Some(SentenceBoundary::after("it.")));
/// assert_eq!(late.text, ". Then rest");
/// assert_eq!(sentences.finish().unwrap(), ".");
/// ```
///
/// [`TranscriptSegment::boundary_before`]: super::TranscriptSegment::boundary_before
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SentenceEnds {
    owed: Owed,
}

/// How the decode that delivered a segment heard the boundary before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SentenceBoundary {
    /// The sentence before goes on into the segment.
    GoesOn,
    /// A sentence ended, on the word and mark the decode wrote there.
    /// `None` when it wrote no mark, or none known to be on a word that
    /// went out.
    Ended(Option<MarkedWord>),
}

/// The word a decode ended a sentence on, and the mark it wrote there.
/// Words can be dropped or rewritten before they are typed, so the mark is
/// typed only after this word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkedWord {
    word: Box<str>,
    mark: ClosingMark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingMark {
    Period,
    QuestionMark,
    ExclamationMark,
}

impl ClosingMark {
    fn from_char(mark: char) -> Option<Self> {
        match mark {
            '.' => Some(Self::Period),
            '?' => Some(Self::QuestionMark),
            '!' => Some(Self::ExclamationMark),
            _ => None,
        }
    }

    pub fn as_char(self) -> char {
        match self {
            Self::Period => '.',
            Self::QuestionMark => '?',
            Self::ExclamationMark => '!',
        }
    }
}

impl MarkedWord {
    pub fn new(word: &str, mark: ClosingMark) -> Self {
        Self {
            word: word.into(),
            mark,
        }
    }

    pub fn word(&self) -> &str {
        &self.word
    }

    pub fn mark(&self) -> ClosingMark {
        self.mark
    }

    fn is(&self, word: &str) -> bool {
        without_closing_mark(word).to_lowercase() == self.word.to_lowercase()
    }
}

impl From<bool> for SentenceBoundary {
    fn from(ended: bool) -> Self {
        if ended {
            Self::Ended(None)
        } else {
            Self::GoesOn
        }
    }
}

impl SentenceBoundary {
    /// How a decode that wrote `text` before a segment heard the boundary:
    /// ended by the one mark that closes `text`, and going on after a mark
    /// inside the last word, as in "U.S." or "...", or after anything else.
    pub fn after(text: &str) -> Self {
        match closing(text) {
            Some((word, mark)) => Self::Ended(Some(MarkedWord::new(word, mark))),
            None => Self::GoesOn,
        }
    }

    /// Whether the sentence before ended, with or without a mark.
    pub fn ended(&self) -> bool {
        matches!(self, Self::Ended(_))
    }

    pub fn marked_word(&self) -> Option<&MarkedWord> {
        match self {
            Self::Ended(marked) => marked.as_ref(),
            Self::GoesOn => None,
        }
    }

    fn closing_mark(&self) -> Option<char> {
        self.marked_word().map(|marked| marked.mark.as_char())
    }

    /// The same reading, its mark kept only when `last_word` is the word
    /// the decode wrote it on.
    #[must_use]
    pub(crate) fn kept_after(self, last_word: &str) -> Self {
        match self {
            Self::Ended(Some(marked)) if !marked.is(last_word) => Self::Ended(None),
            kept => kept,
        }
    }

    /// The same reading, without its mark.
    #[must_use]
    pub(crate) fn unmarked(self) -> Self {
        Self::from(self.ended())
    }
}

/// The last word of `text` and the one mark that closes it as a sentence.
fn closing(text: &str) -> Option<(&str, ClosingMark)> {
    let last = text.chars().next_back()?;
    let mark = ClosingMark::from_char(last)?;
    let kept = &text[..text.len() - last.len_utf8()];
    let word = kept.rsplit(char::is_whitespace).next().unwrap_or_default();
    let closes = !word.is_empty()
        && !word.ends_with(['.', '?', '!'])
        && !(last == '.' && (word.contains('.') || ABBREVIATIONS.contains(&word)));
    closes.then_some((word, mark))
}

/// What the last segment's end owes the next segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Owed {
    /// Nothing typed yet, or it ended on a mark or symbol of its own.
    #[default]
    Nothing,
    /// Its closing mark, held back.
    Mark(char),
    /// It ended on a bare word, so a mark the recognizer adds after that
    /// word was typed belongs here.
    LateMark,
}

/// One segment's text, ready to type after the text before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Punctuated {
    /// Opens with the mark the segment before held back.
    pub text: String,
    /// Type `text` with this. With [`Ending::MarkDeferred`], type nothing
    /// after `text`, so the held mark can still attach.
    pub spacing: Spacing,
}

/// Abbreviations whose period ends no sentence, as in "etc. and more".
const ABBREVIATIONS: [&str; 2] = ["etc", "vs"];

impl SentenceEnds {
    /// Returns `text` to type after the segment before, its own closing
    /// mark held back. [`SentenceBoundary::GoesOn`] drops the mark that
    /// segment owes; anything else opens `text` with it. A segment that
    /// ended on a bare word owes the mark an ended reading carries.
    /// `attachment` is `text`'s own, as [`Corrected`](super::Corrected)
    /// gives it. It drops when a mark opens `text`.
    #[must_use = "the deferred ending is owed to the previous segment"]
    pub fn punctuate(
        &mut self,
        text: &str,
        attachment: Attachment,
        before: Option<SentenceBoundary>,
    ) -> Punctuated {
        let mark = match (std::mem::take(&mut self.owed), before) {
            (Owed::Mark(mark), before) if !goes_on(before.as_ref()) => Some(mark),
            (Owed::LateMark, Some(boundary)) if text.starts_with(spaced_word_char) => {
                boundary.closing_mark()
            }
            _ => None,
        };
        let (mut text, lead) = match mark {
            Some(mark) => (format!("{mark} {text}"), Lead::DeferredEnding),
            None => (text.to_owned(), Lead::Own),
        };
        let ending = match closing(&text) {
            Some((_, mark)) => {
                text.pop();
                self.owed = Owed::Mark(mark.as_char());
                Ending::MarkDeferred
            }
            None => {
                if text.ends_with(spaced_word_char) {
                    self.owed = Owed::LateMark;
                }
                Ending::Spaced
            }
        };
        Punctuated {
            text,
            spacing: Spacing {
                attachment,
                lead,
                ending,
            },
        }
    }

    fn is_deferring(&self) -> bool {
        matches!(self.owed, Owed::Mark(_))
    }

    /// Whether a segment read as `before` goes on from the text before it.
    /// Without a reading, it does unless a closing mark waits.
    pub(crate) fn reads_on(&self, before: Option<&SentenceBoundary>) -> bool {
        match before {
            Some(before) => !before.ended(),
            None => !self.is_deferring(),
        }
    }

    /// The mark the last segment owes, once nothing follows it.
    pub fn finish(&mut self) -> Option<String> {
        match std::mem::take(&mut self.owed) {
            Owed::Mark(mark) => Some(mark.into()),
            Owed::Nothing | Owed::LateMark => None,
        }
    }
}

/// Whether a segment read as `before` goes on with the sentence before it,
/// so that sentence's closing mark drops. Only a reading says so: without
/// one, the mark stays as the recognizer wrote it.
pub(crate) fn goes_on(before: Option<&SentenceBoundary>) -> bool {
    before == Some(&SentenceBoundary::GoesOn)
}

/// A letter or digit of a script written with spaces between words, the
/// only text a late mark sits between: a word before, and a new sentence's
/// first word after it.
fn spaced_word_char(character: char) -> bool {
    character.is_alphanumeric() && !unspaced_script(character)
}

/// Whether `word` ends a sentence: a lone mark, not "U.S." or "etc.".
pub fn ends_sentence(word: &str) -> bool {
    closing(word).is_some()
}

/// `text` without the mark that ends it as a sentence.
pub fn without_closing_mark(text: &str) -> &str {
    match closing(text) {
        Some(_) => &text[..text.len() - 1],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Caret;
    use super::*;

    fn after(previous: &str, ended: Option<SentenceBoundary>, next: &str) -> Punctuated {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate(previous, Attachment::Auto, None);
        sentences.punctuate(next, Attachment::Auto, ended)
    }

    fn typed(text: &str, ending: Ending) -> Punctuated {
        Punctuated {
            text: text.to_owned(),
            spacing: Spacing {
                attachment: Attachment::Auto,
                ending,
                ..Spacing::default()
            },
        }
    }

    fn opened_with_mark(text: &str, ending: Ending) -> Punctuated {
        Punctuated {
            text: text.to_owned(),
            spacing: Spacing {
                attachment: Attachment::Auto,
                lead: Lead::DeferredEnding,
                ending,
            },
        }
    }

    #[test]
    fn a_sentence_the_recognizer_heard_go_on_drops_the_mark() {
        assert_eq!(
            after(
                "I think we should.",
                Some(SentenceBoundary::GoesOn),
                "ship it tomorrow."
            ),
            typed("ship it tomorrow", Ending::MarkDeferred)
        );
        assert_eq!(
            after("Ready?", Some(SentenceBoundary::GoesOn), "or not"),
            typed("or not", Ending::Spaced)
        );
    }

    #[test]
    fn a_sentence_the_recognizer_heard_end_keeps_the_mark() {
        assert_eq!(
            after(
                "I think we should.",
                Some(SentenceBoundary::Ended(None)),
                "Ship it."
            ),
            opened_with_mark(". Ship it", Ending::MarkDeferred)
        );
        assert_eq!(
            after("Really?", Some(SentenceBoundary::Ended(None)), "Yes!"),
            opened_with_mark("? Yes", Ending::MarkDeferred)
        );
    }

    #[test]
    fn a_pause_at_every_word_keeps_one_sentence() {
        let mut sentences = SentenceEnds::default();
        let mut typed_text: Vec<String> = [
            ("don't need vocabulary.", None),
            ("for those.", Some(SentenceBoundary::GoesOn)),
            ("anymore.", Some(SentenceBoundary::GoesOn)),
        ]
        .into_iter()
        .map(|(text, ended)| sentences.punctuate(text, Attachment::Auto, ended).text)
        .collect();
        typed_text.extend(sentences.finish());

        assert_eq!(
            typed_text,
            ["don't need vocabulary", "for those", "anymore", "."]
        );
    }

    #[test]
    fn an_unknown_boundary_types_the_mark() {
        assert_eq!(
            after("We should.", None, "while it"),
            opened_with_mark(". while it", Ending::Spaced)
        );
    }

    #[test]
    fn only_a_lone_closing_mark_is_deferred() {
        for text in ["Ship it.", "Ready?", "Stop!"] {
            assert_eq!(
                SentenceEnds::default()
                    .punctuate(text, Attachment::Auto, None)
                    .spacing
                    .ending,
                Ending::MarkDeferred,
                "{text:?}"
            );
        }
        for text in [
            "Wait...",
            "the U.S.",
            "salsa, etc.",
            "us vs.",
            "done",
            ".",
            "?!",
        ] {
            assert_eq!(
                SentenceEnds::default()
                    .punctuate(text, Attachment::Auto, None)
                    .spacing
                    .ending,
                Ending::Spaced,
                "{text:?}"
            );
        }
    }

    #[test]
    fn a_reading_says_whether_the_next_text_reads_on() {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate("We should go.", Attachment::Auto, None);
        assert!(sentences.reads_on(Some(&SentenceBoundary::GoesOn)));
        assert!(!sentences.reads_on(Some(&SentenceBoundary::Ended(None))));
        assert!(!sentences.reads_on(None));
        let _ = sentences.punctuate("now", Attachment::Auto, Some(SentenceBoundary::GoesOn));
        assert!(sentences.reads_on(None));
    }

    #[test]
    fn an_owed_mark_meets_the_text_before_it() {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate("okay.", Attachment::Auto, None);
        let next = sentences.punctuate(
            "/help",
            Attachment::Spaced,
            Some(SentenceBoundary::Ended(None)),
        );
        let typed = Caret::between("okay", "").insert_with(&next.text, next.spacing);
        assert_eq!(format!("okay{typed}"), "okay. /help");

        let _ = sentences.punctuate("src.", Attachment::Auto, None);
        let goes_on =
            sentences.punctuate("/main", Attachment::Joined, Some(SentenceBoundary::GoesOn));
        assert_eq!(goes_on.spacing.attachment, Attachment::Joined);
    }

    #[test]
    fn finish_types_the_deferred_mark_once() {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate("Ready?", Attachment::Auto, None);
        assert_eq!(sentences.finish().as_deref(), Some("?"));
        assert_eq!(sentences.finish(), None);
    }

    #[test]
    fn a_mark_the_recognizer_wrote_late_follows_the_bare_word_it_ends() {
        let opening = |previous, before| after(previous, before, "But why").text;
        assert_eq!(
            opening("it works", Some(SentenceBoundary::after("works."))),
            ". But why"
        );
        assert_eq!(
            opening("it works", Some(SentenceBoundary::after("works?"))),
            "? But why"
        );
        assert_eq!(
            opening("version 2", Some(SentenceBoundary::after("works!"))),
            "! But why"
        );
        // No mark to type: an older server, a sentence that goes on, no reading.
        assert_eq!(
            opening("it works", Some(SentenceBoundary::Ended(None))),
            "But why"
        );
        assert_eq!(
            opening("it works", Some(SentenceBoundary::GoesOn)),
            "But why"
        );
        assert_eq!(opening("it works", None), "But why");
        // Text already ending on a mark or symbol owes none.
        assert_eq!(
            opening("it works,", Some(SentenceBoundary::after("works."))),
            "But why"
        );
        assert_eq!(
            opening("see the U.S.", Some(SentenceBoundary::after("works."))),
            "But why"
        );
        assert_eq!(
            opening("open (", Some(SentenceBoundary::after("works."))),
            "But why"
        );
        // A held mark wins over the late one.
        assert_eq!(
            opening("is it?", Some(SentenceBoundary::after("works."))),
            "? But why"
        );
        // A late mark sits only between words of a script written with
        // spaces, so it never needs other spacing than a held mark's.
        assert_eq!(
            after(
                "She said “stop",
                Some(SentenceBoundary::after("works!")),
                "” and left"
            )
            .text,
            "” and left"
        );
        assert_eq!(
            after("你好", Some(SentenceBoundary::after("works!")), "世界").text,
            "世界"
        );
        assert_eq!(
            after(
                "it works",
                Some(SentenceBoundary::after("works.")),
                "../src"
            )
            .text,
            "../src"
        );
    }

    #[test]
    fn a_late_mark_needs_a_bare_word_typed_before_it_and_never_types_at_the_end() {
        let mut sentences = SentenceEnds::default();
        let ended = Some(SentenceBoundary::after("works."));
        assert_eq!(
            sentences.punctuate("But", Attachment::Auto, ended).text,
            "But"
        );
        assert_eq!(sentences.finish(), None);
    }
}
