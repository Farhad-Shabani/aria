//! Sentence endings across streamed segments.

use std::borrow::Cow;

use super::spacing::{Attachment, Ending, Lead, Spacing, unspaced_script};

/// Holds back the mark that ends a streamed segment until the next one
/// shows whether the sentence went on.
///
/// A segment decoded alone ends as a sentence, so a pause mid-sentence
/// types "should. While it". The next decode hears the words before that
/// pause, and [`TranscriptSegment::boundary_before`] carries its reading.
/// That reading also brings a mark the recognizer wrote only after the word
/// before it was typed. [`SegmentCorrector`](super::SegmentCorrector) checks
/// that word against the last one it got. Type [`SentenceEnds::punctuate`] per segment, then
/// [`SentenceEnds::finish`] when nothing follows.
///
/// ```
/// use aria_kit::transcription::{
///     Attachment, ClosingMark, Ending, SentenceBoundary, SentenceEnds,
/// };
///
/// let mut sentences = SentenceEnds::default();
/// let auto = Attachment::Auto;
/// let first = sentences.punctuate("I think we should.", auto, SentenceBoundary::Unknown);
/// assert_eq!(first.text, "I think we should");
/// assert_eq!(first.spacing.ending, Ending::MarkDeferred);
/// let goes_on = sentences.punctuate("ship it", auto, SentenceBoundary::GoesOn);
/// assert_eq!(goes_on.text, "ship it");
/// let late = SentenceBoundary::Marked(ClosingMark::Period);
/// let late = sentences.punctuate("Then rest.", auto, late);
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
/// The words it read may be dropped or rewritten before they are typed, so
/// a mark it wrote names its word.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum HeardBoundary {
    #[default]
    Unknown,
    /// The sentence before goes on into the segment.
    GoesOn,
    /// As [`GoesOn`](Self::GoesOn), after a comma. It names no word, since a
    /// comma read on the wrong word only keeps a repeat.
    GoesOnAfterComma,
    /// A sentence ended, and the decode wrote no mark there, or none known
    /// to be on a word that went out.
    Ended,
    /// A sentence ended on this word and mark.
    Marked(MarkedWord),
}

/// The boundary before text about to be typed, read against the text
/// typed before it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SentenceBoundary {
    /// No decode read it.
    #[default]
    Unknown,
    /// The sentence before goes on into the text.
    GoesOn,
    /// As [`GoesOn`](Self::GoesOn), after a comma, so words said again there
    /// may be meant: "if you do, do it today".
    GoesOnAfterComma,
    /// A sentence ended, with no mark to type there.
    Ended,
    /// A sentence ended on the last word typed, which this mark closes.
    Marked(ClosingMark),
}

/// The word a decode ended a sentence on, and the mark it wrote there.
#[derive(Clone, PartialEq, Eq)]
pub struct MarkedWord {
    word: Box<str>,
    mark: ClosingMark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosingMark {
    Period,
    Question,
    /// `؟`, which Persian and Arabic write.
    ArabicQuestion,
    Exclamation,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum WordEnd {
    #[default]
    Decoded,
    Spelling,
    Number,
}

const COMMAS: [char; 2] = [',', '،'];

impl ClosingMark {
    pub(super) fn ends_form(next: Option<char>) -> bool {
        next.is_none_or(|c| {
            c.is_whitespace() || matches!(c, ')' | ']' | '}' | '"' | '\'' | '’' | '”' | '»')
        })
    }

    pub(super) fn shared_by(spelling: &str, mut rest: impl Iterator<Item = char>) -> Option<char> {
        let mark = rest.next()?;
        (Self::is_mark(mark) && spelling.ends_with(mark) && Self::ends_form(rest.next()))
            .then_some(mark)
    }

    pub(super) fn is_mark(character: char) -> bool {
        Self::from_char(character).is_some()
    }

    fn trailing(text: &str) -> Option<Self> {
        let mut chars = text.chars().rev();
        let mark = Self::from_char(chars.next()?)?;
        let before = chars.next()?;
        (!before.is_whitespace() && Self::from_char(before).is_none()).then_some(mark)
    }

    fn from_char(mark: char) -> Option<Self> {
        match mark {
            '.' => Some(Self::Period),
            '?' => Some(Self::Question),
            '؟' => Some(Self::ArabicQuestion),
            '!' => Some(Self::Exclamation),
            _ => None,
        }
    }

    fn as_char(self) -> char {
        match self {
            Self::Period => '.',
            Self::Question => '?',
            Self::ArabicQuestion => '؟',
            Self::Exclamation => '!',
        }
    }
}

impl MarkedWord {
    /// `word` is the word as decoded, without `mark`.
    pub fn new(word: impl Into<Box<str>>, mark: ClosingMark) -> Self {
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

impl std::fmt::Debug for MarkedWord {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MarkedWord")
            .field("bytes", &self.word.len())
            .field("mark", &self.mark)
            .finish()
    }
}

impl HeardBoundary {
    pub(crate) fn between(text: &str, next: Option<&str>) -> Self {
        match closing(text) {
            Some((word, mark)) => Self::Marked(MarkedWord::new(word, mark)),
            None if text.ends_with(COMMAS) => Self::GoesOnAfterComma,
            // A dot the time formatter retains may end the sentence too.
            // Neither erase a deferred one nor add one to a bare word.
            None if super::layer::retains_meridiem_period(text, next) => Self::Unknown,
            None => Self::GoesOn,
        }
    }

    /// Whether the sentence before ended, with or without a mark. `None`
    /// when no decode settled it.
    pub fn ended(&self) -> Option<bool> {
        match self {
            Self::Unknown => None,
            Self::GoesOn | Self::GoesOnAfterComma => Some(false),
            Self::Ended | Self::Marked(_) => Some(true),
        }
    }

    pub fn marked_word(&self) -> Option<&MarkedWord> {
        match self {
            Self::Marked(marked) => Some(marked),
            Self::Unknown | Self::GoesOn | Self::GoesOnAfterComma | Self::Ended => None,
        }
    }

    #[must_use]
    pub(crate) fn unmarked(self) -> Self {
        match self {
            Self::Marked(_) => Self::Ended,
            unmarked => unmarked,
        }
    }

    /// The boundary before text typed after `last_word`. The mark stays
    /// only when `last_word` is the word the decode wrote it on.
    pub(crate) fn after_word(&self, last_word: &str) -> SentenceBoundary {
        match self {
            Self::Unknown => SentenceBoundary::Unknown,
            Self::GoesOn => SentenceBoundary::GoesOn,
            Self::GoesOnAfterComma => SentenceBoundary::GoesOnAfterComma,
            Self::Marked(marked) if marked.is(last_word) => SentenceBoundary::Marked(marked.mark),
            Self::Ended | Self::Marked(_) => SentenceBoundary::Ended,
        }
    }
}

impl SentenceBoundary {
    pub(super) fn after_correction(decoded: &str, corrected: &str, end: WordEnd) -> Self {
        if let Some((_, mark)) = closing(decoded)
            && corrected.ends_with(mark.as_char())
        {
            return match end {
                WordEnd::Spelling => Self::Ended,
                WordEnd::Decoded | WordEnd::Number => Self::Marked(mark),
            };
        }
        // A time's punctuation after expansion ("three p.m." → "3 PM.")
        // comes from the formatter, unlike a literal dot in the source.
        if end == WordEnd::Number && ClosingMark::trailing(decoded).is_some() {
            return Self::after(corrected);
        }
        if corrected.ends_with(COMMAS) {
            Self::GoesOnAfterComma
        } else {
            Self::GoesOn
        }
    }

    pub fn after(text: &str) -> Self {
        match closing(text) {
            Some((_, mark)) => Self::Marked(mark),
            None if text.ends_with(COMMAS) => Self::GoesOnAfterComma,
            None => Self::GoesOn,
        }
    }

    pub fn ended(self) -> bool {
        matches!(self, Self::Ended | Self::Marked(_))
    }
}

fn closing(text: &str) -> Option<(&str, ClosingMark)> {
    let mark = ClosingMark::trailing(text)?;
    let stem = text.strip_suffix(mark.as_char())?;
    let word = stem.rsplit(char::is_whitespace).next()?;
    (mark != ClosingMark::Period || !word.contains('.')).then_some((word, mark))
}

/// How a dropped repeat of the last word typed ended: "it." after "send it".
/// A hyphen counts as bare. Any other mark, as in "it...", can't move to a
/// word already typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepeatEnd {
    Bare,
    Comma,
    Mark(ClosingMark),
}

impl RepeatEnd {
    pub(crate) fn of(word: &str) -> Option<Self> {
        match closing(word) {
            Some((_, mark)) => Some(Self::Mark(mark)),
            None if word.ends_with(',') => Some(Self::Comma),
            None if word.ends_with(|c: char| c.is_ascii_punctuation() && c != '-') => None,
            None => Some(Self::Bare),
        }
    }

    pub(crate) fn as_char(self) -> Option<char> {
        match self {
            Self::Bare => None,
            Self::Comma => Some(','),
            Self::Mark(mark) => Some(mark.as_char()),
        }
    }
}

/// What the last segment's end owes the next segment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum Owed {
    /// Nothing typed yet, or it ended on a mark or symbol of its own.
    #[default]
    Nothing,
    /// Its closing mark, held back.
    Mark(ClosingMark),
    /// It ended on a bare word, so a mark the recognizer adds after that
    /// word was typed belongs here.
    LateMark,
    /// The comma of a dropped repeat of its last word.
    Comma,
}

impl Owed {
    pub(super) fn after(
        decoded: &str,
        corrected: Option<&str>,
        boundary: SentenceBoundary,
    ) -> Self {
        match boundary {
            SentenceBoundary::Marked(mark) => Self::Mark(mark),
            _ if decoded.ends_with(spaced_word_char)
                && corrected.is_none_or(|text| text.ends_with(spaced_word_char)) =>
            {
                Self::LateMark
            }
            _ => Self::Nothing,
        }
    }
}

/// One segment's text, ready to type after the text before it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Punctuated {
    /// Opens with the mark owed to the text before it, if any.
    pub text: String,
    /// Type `text` with this. With [`Ending::MarkDeferred`], type nothing
    /// after `text`, so the deferred mark can still attach.
    pub spacing: Spacing,
}

impl SentenceEnds {
    /// Returns `text` to type after the segment before, its own closing
    /// mark held back. A sentence that goes on drops the mark that segment
    /// owes. Otherwise, the mark opens `text`. A segment that ended on a bare
    /// word owes the mark an ended reading carries. The comma of a dropped
    /// repeat opens `text` unless that mark replaces it.
    /// `attachment` is `text`'s own, as [`Corrected`](super::Corrected)
    /// gives it. It drops when a mark opens `text`.
    #[must_use = "the deferred ending is owed to the previous segment"]
    pub fn punctuate(
        &mut self,
        text: &str,
        attachment: Attachment,
        before: SentenceBoundary,
    ) -> Punctuated {
        self.punctuate_with(
            Cow::Borrowed(text),
            attachment,
            before,
            Owed::after(text, None, SentenceBoundary::after(text)),
        )
    }

    pub(super) fn punctuate_with(
        &mut self,
        text: Cow<'_, str>,
        attachment: Attachment,
        before: SentenceBoundary,
        owed: Owed,
    ) -> Punctuated {
        let mark = match (std::mem::replace(&mut self.owed, owed), before) {
            (Owed::Mark(mark), before) if !goes_on(before) => Some(mark.as_char()),
            (Owed::LateMark | Owed::Comma, SentenceBoundary::Marked(mark))
                if text.starts_with(spaced_word_char) =>
            {
                Some(mark.as_char())
            }
            (Owed::Comma, _) => Some(','),
            _ => None,
        };
        let (mut text, lead) = match mark {
            Some(mark) => (format!("{mark} {text}"), Lead::DeferredEnding),
            None => (text.into_owned(), Lead::Own),
        };
        let ending = if self.is_deferring() {
            text.pop();
            Ending::MarkDeferred
        } else {
            Ending::Spaced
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

    /// Makes the last word typed owe the end of its dropped repeat, unless it
    /// ended on a mark or symbol of its own. The repeat was heard later, so its
    /// end replaces a mark still owed: "send it.", then "it?".
    pub(crate) fn end_last_word(&mut self, end: RepeatEnd) {
        if self.owed != Owed::Nothing {
            self.owed = match end {
                RepeatEnd::Bare => Owed::LateMark,
                RepeatEnd::Comma => Owed::Comma,
                RepeatEnd::Mark(mark) => Owed::Mark(mark),
            };
        }
    }

    fn is_deferring(&self) -> bool {
        matches!(self.owed, Owed::Mark(_))
    }

    /// Whether a segment read as `before` goes on from the text before it.
    /// Without a reading, it does unless a closing mark waits.
    pub(crate) fn reads_on(&self, before: SentenceBoundary) -> bool {
        match before {
            SentenceBoundary::Unknown => !self.is_deferring(),
            SentenceBoundary::GoesOn | SentenceBoundary::GoesOnAfterComma => true,
            SentenceBoundary::Ended | SentenceBoundary::Marked(_) => false,
        }
    }

    /// The closing mark the last segment owes, once nothing follows it.
    pub fn finish(&mut self) -> Option<String> {
        match std::mem::take(&mut self.owed) {
            Owed::Mark(mark) => Some(mark.as_char().into()),
            Owed::Nothing | Owed::LateMark | Owed::Comma => None,
        }
    }
}

/// Whether a segment read as `before` goes on with the sentence before it,
/// so that sentence's closing mark drops. Only a reading says so: without
/// one, the mark stays as the recognizer wrote it.
pub(crate) fn goes_on(before: SentenceBoundary) -> bool {
    matches!(
        before,
        SentenceBoundary::GoesOn | SentenceBoundary::GoesOnAfterComma
    )
}

/// A letter or digit of a script written with spaces between words, the
/// only text a late mark sits between: a word before, and a new sentence's
/// first word after it.
fn spaced_word_char(character: char) -> bool {
    character.is_alphanumeric() && !unspaced_script(character)
}

/// Whether `word` ends a sentence: a lone mark, not the final dot in "U.S.".
pub fn ends_sentence(word: &str) -> bool {
    closing(word).is_some()
}

/// `text` without the mark that ends it as a sentence.
pub fn without_closing_mark(text: &str) -> &str {
    match closing(text) {
        Some((_, mark)) => &text[..text.len() - mark.as_char().len_utf8()],
        None => text,
    }
}

/// `text` without the mark it opens with when `lead` says the text before
/// it owed one: `. Then` → `Then`. A following segment may still drop that
/// mark, so text shown or typed elsewhere leaves it out.
pub fn without_owed_mark(text: &str, lead: Lead) -> &str {
    match lead {
        Lead::Own => text,
        Lead::DeferredEnding => text
            .strip_prefix(|c| ClosingMark::is_mark(c) || COMMAS.contains(&c))
            .map_or(text, str::trim_start),
    }
}

#[cfg(test)]
mod tests {
    use super::super::Caret;
    use super::*;

    #[test]
    fn an_owed_mark_leaves_only_text_that_opens_with_it() {
        assert_eq!(
            without_owed_mark(". Then go", Lead::DeferredEnding),
            "Then go"
        );
        assert_eq!(without_owed_mark("?", Lead::DeferredEnding), "");
        assert_eq!(without_owed_mark(". Then go", Lead::Own), ". Then go");
    }

    fn after(previous: &str, ended: SentenceBoundary, next: &str) -> Punctuated {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate(previous, Attachment::Auto, SentenceBoundary::Unknown);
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
                SentenceBoundary::GoesOn,
                "ship it tomorrow."
            ),
            typed("ship it tomorrow", Ending::MarkDeferred)
        );
        assert_eq!(
            after("Ready?", SentenceBoundary::GoesOn, "or not"),
            typed("or not", Ending::Spaced)
        );
    }

    #[test]
    fn a_sentence_the_recognizer_heard_end_keeps_the_mark() {
        assert_eq!(
            after("I think we should.", SentenceBoundary::Ended, "Ship it."),
            opened_with_mark(". Ship it", Ending::MarkDeferred)
        );
        assert_eq!(
            after("Really?", SentenceBoundary::Ended, "Yes!"),
            opened_with_mark("? Yes", Ending::MarkDeferred)
        );
        assert_eq!(
            after("خوبی؟", SentenceBoundary::Ended, "آره."),
            opened_with_mark("؟ آره", Ending::MarkDeferred)
        );
    }

    #[test]
    fn stripping_a_persian_question_mark_preserves_the_word() {
        assert_eq!(without_closing_mark("خوبی؟"), "خوبی");
    }

    #[test]
    fn a_persian_comma_continues_the_sentence() {
        assert_eq!(
            SentenceBoundary::after("سلام،"),
            SentenceBoundary::GoesOnAfterComma
        );
    }

    #[test]
    fn a_pause_at_every_word_keeps_one_sentence() {
        let mut sentences = SentenceEnds::default();
        let mut typed_text: Vec<String> = [
            ("don't need vocabulary.", SentenceBoundary::Unknown),
            ("for those.", SentenceBoundary::GoesOn),
            ("anymore.", SentenceBoundary::GoesOn),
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
            after("We should.", SentenceBoundary::Unknown, "while it"),
            opened_with_mark(". while it", Ending::Spaced)
        );
    }

    #[test]
    fn only_a_lone_closing_mark_is_deferred() {
        for text in [
            "Ship it.",
            "Ready?",
            "Stop!",
            "salsa, etc.",
            "us vs.",
            "main.rs works.",
        ] {
            assert_eq!(
                SentenceEnds::default()
                    .punctuate(text, Attachment::Auto, SentenceBoundary::Unknown)
                    .spacing
                    .ending,
                Ending::MarkDeferred,
                "{text:?}"
            );
        }
        for text in [
            "Wait...",
            "the U.S.",
            "open main.rs.",
            "it cost $2,695.45.",
            "done",
            ".",
            "?!",
        ] {
            assert_eq!(
                SentenceEnds::default()
                    .punctuate(text, Attachment::Auto, SentenceBoundary::Unknown)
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
        let _ = sentences.punctuate("We should go.", Attachment::Auto, SentenceBoundary::Unknown);
        assert!(sentences.reads_on(SentenceBoundary::GoesOn));
        assert!(!sentences.reads_on(SentenceBoundary::Ended));
        assert!(!sentences.reads_on(SentenceBoundary::Unknown));
        let _ = sentences.punctuate("now", Attachment::Auto, SentenceBoundary::GoesOn);
        assert!(sentences.reads_on(SentenceBoundary::Unknown));
    }

    #[test]
    fn an_owed_mark_meets_the_text_before_it() {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate("okay.", Attachment::Auto, SentenceBoundary::Unknown);
        let next = sentences.punctuate("/help", Attachment::Spaced, SentenceBoundary::Ended);
        let typed = Caret::between("okay", "").insert_with(&next.text, next.spacing);
        assert_eq!(format!("okay{typed}"), "okay. /help");

        let _ = sentences.punctuate("src.", Attachment::Auto, SentenceBoundary::Unknown);
        let goes_on = sentences.punctuate("/main", Attachment::Joined, SentenceBoundary::GoesOn);
        assert_eq!(goes_on.spacing.attachment, Attachment::Joined);
    }

    #[test]
    fn finish_types_the_deferred_mark_once() {
        let mut sentences = SentenceEnds::default();
        let _ = sentences.punctuate("Ready?", Attachment::Auto, SentenceBoundary::Unknown);
        assert_eq!(sentences.finish().as_deref(), Some("?"));
        assert_eq!(sentences.finish(), None);
    }

    #[test]
    fn a_mark_the_recognizer_wrote_late_follows_the_bare_word_it_ends() {
        let opening = |previous, before| after(previous, before, "But why").text;
        assert_eq!(
            opening("it works", SentenceBoundary::Marked(ClosingMark::Period)),
            ". But why"
        );
        assert_eq!(
            opening("it works", SentenceBoundary::Marked(ClosingMark::Question)),
            "? But why"
        );
        assert_eq!(
            opening(
                "version 2",
                SentenceBoundary::Marked(ClosingMark::Exclamation)
            ),
            "! But why"
        );
        // No mark to type: an older server, a sentence that goes on, no reading.
        assert_eq!(opening("it works", SentenceBoundary::Ended), "But why");
        assert_eq!(opening("it works", SentenceBoundary::GoesOn), "But why");
        assert_eq!(opening("it works", SentenceBoundary::Unknown), "But why");
        // Text already ending on a mark or symbol owes none.
        assert_eq!(
            opening("it works,", SentenceBoundary::Marked(ClosingMark::Period)),
            "But why"
        );
        assert_eq!(
            opening(
                "see the U.S.",
                SentenceBoundary::Marked(ClosingMark::Period)
            ),
            "But why"
        );
        assert_eq!(
            opening("open (", SentenceBoundary::Marked(ClosingMark::Period)),
            "But why"
        );
        // A deferred mark wins over the late one.
        assert_eq!(
            opening("is it?", SentenceBoundary::Marked(ClosingMark::Period)),
            "? But why"
        );
        // A late mark sits only between words of a script written with
        // spaces, so it never needs other spacing than a deferred mark's.
        assert_eq!(
            after(
                "She said “stop",
                SentenceBoundary::Marked(ClosingMark::Exclamation),
                "” and left"
            )
            .text,
            "” and left"
        );
        assert_eq!(
            after(
                "你好",
                SentenceBoundary::Marked(ClosingMark::Exclamation),
                "世界"
            )
            .text,
            "世界"
        );
        assert_eq!(
            after(
                "it works",
                SentenceBoundary::Marked(ClosingMark::Period),
                "../src"
            )
            .text,
            "../src"
        );
    }

    #[test]
    fn a_late_mark_needs_a_bare_word_typed_before_it_and_never_types_at_the_end() {
        let mut sentences = SentenceEnds::default();
        let ended = SentenceBoundary::Marked(ClosingMark::Period);
        assert_eq!(
            sentences.punctuate("But", Attachment::Auto, ended).text,
            "But"
        );
        assert_eq!(sentences.finish(), None);
    }
}
