//! Correcting a dictation's segments as they stream in.

use std::ops::Deref;
use std::sync::Arc;

use super::super::sentences::{
    HeardBoundary, Owed, Punctuated, SentenceBoundary, SentenceEnds, without_owed_mark,
};
use super::super::spacing::{Attachment, Caret, Ending, Lead, Spacing};
use super::super::{DroppedWords, Language, Sources, TranscriptSegment};
use super::correction::{CorrectionMode, PhraseEdges, Preceding};
use super::deferred::{DeferredWords, Undeferred};
use super::disfluencies::StreamedHesitations;
use super::{Corrected, VocabularyMatcher, Writing};
#[cfg(feature = "latency-bench")]
use crate::marks;

/// Corrects each segment of a dictation after the text typed before it,
/// holding back what the next segment may still change.
///
/// ```
/// use aria_kit::transcription::{HeardBoundary, SegmentCorrector, VocabularyMatcher};
///
/// let vocabulary = VocabularyMatcher::default();
/// let mut corrector = SegmentCorrector::new(&vocabulary);
/// let typed = corrector.push("open user underscore", &HeardBoundary::Unknown).unwrap();
/// assert_eq!(typed.text, "open user");
/// assert!(corrector.is_holding());
/// let typed = corrector.push("id.", &HeardBoundary::GoesOn).unwrap();
/// assert_eq!(typed.text, "_id");
/// let end = corrector.finish();
/// assert_eq!(end.mark.unwrap().text, ".");
/// assert_eq!(end.text, "open user_id.");
/// ```
pub struct SegmentCorrector<'a> {
    vocabulary: Vocabulary<'a>,
    mode: CorrectionMode,
    mark_timing: MarkTiming,
    hesitations: StreamedHesitations,
    words: DeferredWords,
    after_symbol: bool,
    sentences: SentenceEnds,
    /// Everything typed so far, spaced as typed.
    text: String,
    /// The last word pushed, as heard. A mark a later decode wrote on
    /// another word is on one that was dropped or rewritten on its way here.
    last_word: String,
}

impl<'a> SegmentCorrector<'a> {
    /// For segments decoded as they stream, whose closing marks wait for
    /// the next segment to show whether the sentence ended.
    pub fn new(vocabulary: &'a VocabularyMatcher) -> Self {
        Self::new_with(vocabulary, MarkTiming::Deferred)
    }

    /// For segments of one decode of the whole recording, whose closing
    /// marks type as decoded.
    pub fn keeping_marks(vocabulary: &'a VocabularyMatcher) -> Self {
        Self::new_with(vocabulary, MarkTiming::AsDecoded)
    }

    fn new_with(vocabulary: &'a VocabularyMatcher, mark_timing: MarkTiming) -> Self {
        Self {
            vocabulary: Vocabulary::Borrowed(vocabulary),
            mode: CorrectionMode::ENGLISH_COMMANDS,
            mark_timing,
            hesitations: StreamedHesitations::default(),
            words: DeferredWords::default(),
            after_symbol: false,
            sentences: SentenceEnds::default(),
            text: String::new(),
            last_word: String::new(),
        }
    }

    pub fn with_writing(mut self, writing: Writing) -> Self {
        self.mode.writing = writing;
        self
    }

    /// Corrects text heard in `language`, as
    /// [`VocabularyMatcher::correct_spoken_in`] does. English by default.
    pub fn with_language(mut self, language: Language) -> Self {
        self.mode.language = language;
        self
    }

    /// Drops English fillers, as
    /// [`RemoveHesitations`](super::RemoveHesitations) does, also when a
    /// segment follows an amount or dropped filler from the one before.
    /// English only.
    pub fn without_hesitations(mut self) -> Self {
        self.mode.drop_hesitations();
        self
    }

    /// Drops words said again by accident, as
    /// [`RemoveRepeats`](super::RemoveRepeats) does, also when a segment
    /// repeats the end of the one before. English only.
    pub fn without_repeats(mut self) -> Self {
        self.mode.drop_repeats();
        self
    }

    /// Corrects every segment from the next one on with `vocabulary`. Held
    /// words wait as heard, so they are corrected with it too.
    pub fn set_vocabulary(&mut self, vocabulary: Arc<VocabularyMatcher>) {
        self.vocabulary = Vocabulary::Shared(vocabulary);
    }

    /// The text to type for `segment`: the words deferred before it, then its
    /// own up to those the next segment may still change. `None` when it
    /// has nothing to type. `heard_before` is how the decode heard the word
    /// before `segment`. A mark it wrote there is typed only when that word
    /// is the last one pushed.
    #[must_use = "the corrector counts the text as typed"]
    pub fn push(&mut self, segment: &str, heard_before: &HeardBoundary) -> Option<Punctuated> {
        self.push_with(
            segment,
            heard_before,
            Sources::default(),
            DroppedWords::Nowhere,
        )
        .map(|typed| typed.punctuated)
    }

    /// Corrects `text` for `segment` (normally `segment.as_str()`, or
    /// externally rewritten text). The segment supplies the word positions,
    /// dropped-word marker, and preceding boundary.
    #[must_use = "the corrector counts the text as typed"]
    pub fn push_sourced(&mut self, segment: &TranscriptSegment, text: &str) -> Option<Sourced> {
        self.push_with(
            text,
            segment.boundary_before(),
            segment.sources_of(text),
            segment.dropped_words(),
        )
    }

    fn push_with(
        &mut self,
        segment: &str,
        heard_before: &HeardBoundary,
        mut sources: Sources,
        dropped_words: DroppedWords,
    ) -> Option<Sourced> {
        #[cfg(feature = "latency-bench")]
        let pass = Pass::start(
            self.words
                .deferred_sources()
                .unwrap_or_default()
                .iter()
                .chain(sources.ordinals())
                .copied(),
        );
        let boundary_before = match self.mark_timing {
            MarkTiming::Deferred => heard_before.after_word(&self.last_word),
            // Every mark stays as decoded, so no reading drops a held one.
            MarkTiming::AsDecoded => SentenceBoundary::Unknown,
        };
        let cleaned;
        let segment = if self.mode.drops_hesitations() {
            match self
                .hesitations
                .remove_from(segment, boundary_before, dropped_words)
            {
                Some(changed) => {
                    if changed.dropped {
                        sources.merge();
                    }
                    cleaned = changed.text;
                    cleaned.as_str()
                }
                None => segment,
            }
        } else {
            segment
        };
        if let Some(last) = segment.split_whitespace().next_back() {
            self.last_word.clear();
            self.last_word.push_str(last);
        }
        self.words.record_dropped(dropped_words);
        // Deferred words can't go on into a new sentence, so they're corrected
        // on their own first: "H T T P", then "S now" after a sentence end.
        let ended = if boundary_before.ended() {
            self.words
                .finish(&self.mode)
                .and_then(|deferred| self.correct(deferred))
        } else {
            None
        };
        let (text, sentences, after_symbol) = (&self.text, &self.sentences, self.after_symbol);
        let undeferred = self.words.defer(
            segment,
            sources,
            boundary_before,
            &self.mode,
            &self.vocabulary,
            |ended_before| preceding(text, sentences, ended_before, after_symbol),
        );
        let typed = self.correct(undeferred);
        #[cfg(feature = "latency-bench")]
        pass.end(self.words.deferred_sources());
        match (ended, typed) {
            (Some(ended), Some(typed)) => Some(joined(ended, typed)),
            (ended, typed) => ended.or(typed),
        }
    }

    /// A pause releases deferred words except a named slash or backslash,
    /// letters, a filename whose case the next word may still change, or a
    /// word said twice that the next one may show to be meant. Unless such a
    /// word waits, [`without_repeats`](Self::without_repeats) keeps a repeat
    /// said after the pause.
    #[must_use = "the corrector counts the text as typed"]
    pub fn release_paused(&mut self) -> Option<Punctuated> {
        self.release_paused_sourced().map(|typed| typed.punctuated)
    }

    #[must_use = "the corrector counts the text as typed"]
    pub fn release_paused_sourced(&mut self) -> Option<Sourced> {
        self.hesitations.record_break();
        let deferred = self
            .words
            .release_paused(&self.mode, &self.vocabulary, &self.text)?;
        self.correct_deferred(deferred)
    }

    pub fn is_holding(&self) -> bool {
        self.words.is_deferring()
    }

    /// Everything typed so far, without what is still deferred.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The deferred words as they would type if nothing followed. Any
    /// closing mark owed by the text before them is left out so the preview
    /// contains only the deferred words.
    pub fn deferred_words(&self) -> Option<String> {
        let deferred = self.words.peek_finish(&self.mode)?;
        if deferred.text.is_empty() {
            return None;
        }
        let (corrected, _, ending) = self.correct_text(
            deferred.text,
            deferred.boundary_before,
            deferred.phrase_edges,
        );
        if corrected.text.is_empty() {
            return None;
        }
        let punctuated = match self.mark_timing {
            MarkTiming::Deferred => self.sentences.clone().punctuate_with(
                corrected.text.into(),
                corrected.attachment,
                deferred.boundary_before,
                ending,
            ),
            MarkTiming::AsDecoded => Punctuated {
                text: corrected.text,
                spacing: Spacing::default(),
            },
        };
        let text = without_owed_mark(&punctuated.text, punctuated.spacing.lead);
        (!text.is_empty()).then(|| text.to_owned())
    }

    pub fn finish(self) -> StreamEnd {
        let SourcedEnd { words, mark, text } = self.finish_sourced();
        StreamEnd {
            words: words.map(|words| words.punctuated),
            mark: mark.map(|mark| mark.punctuated),
            text,
        }
    }

    pub fn finish_sourced(mut self) -> SourcedEnd {
        let words = self
            .words
            .finish(&self.mode)
            .and_then(|deferred| self.correct_deferred(deferred));
        let mark = self.sentences.finish().map(|mark| Sourced {
            punctuated: self.keep(owed(mark, Ending::Open)),
            sources: Sources::default(),
        });
        SourcedEnd {
            words,
            mark,
            text: self.text,
        }
    }

    fn correct_deferred(&mut self, deferred: Undeferred) -> Option<Sourced> {
        #[cfg(feature = "latency-bench")]
        let pass = Pass::start(deferred.sources.ordinals().iter().copied());
        let typed = self.correct(deferred);
        #[cfg(feature = "latency-bench")]
        pass.end(self.words.deferred_sources());
        typed
    }

    fn correct_text(
        &self,
        text: String,
        boundary_before: SentenceBoundary,
        phrase_edges: PhraseEdges,
    ) -> (Corrected, bool, Owed) {
        let before = preceding(
            &self.text,
            &self.sentences,
            boundary_before,
            self.after_symbol,
        );
        let (corrected, after_symbol, boundary) =
            self.vocabulary.correct_spoken_after_with_phrases(
                &text,
                before,
                self.mode.writing,
                &self.mode.language,
                phrase_edges,
            );
        let ending = Owed::after(&text, corrected.as_ref().map(|c| c.text.as_str()), boundary);
        let corrected = corrected.unwrap_or(Corrected {
            text,
            attachment: Attachment::default(),
        });
        (corrected, after_symbol, ending)
    }

    fn correct(&mut self, undeferred: Undeferred) -> Option<Sourced> {
        let mark = match (undeferred.repeat_end, self.mark_timing) {
            (None, _) => None,
            (Some(end), MarkTiming::Deferred) => {
                self.sentences.end_last_word(end);
                None
            }
            (Some(end), MarkTiming::AsDecoded) => end
                .as_char()
                .filter(|_| self.text.ends_with(char::is_alphanumeric)),
        };
        if undeferred.text.is_empty() {
            let mark = mark?;
            return Some(Sourced {
                punctuated: self.keep(owed(mark.into(), Ending::Spaced)),
                sources: undeferred.sources,
            });
        }
        let Undeferred {
            text,
            phrase_edges,
            boundary_before,
            sources,
            ..
        } = undeferred;
        let (corrected, after_symbol, ending) =
            self.correct_text(text, boundary_before, phrase_edges);
        self.after_symbol = after_symbol;
        let punctuated = self.punctuate(corrected, boundary_before, mark, ending)?;
        Some(Sourced {
            punctuated,
            sources,
        })
    }

    /// `mark` ends the text before `corrected`.
    fn punctuate(
        &mut self,
        corrected: Corrected,
        boundary_before: SentenceBoundary,
        mark: Option<char>,
        ending: Owed,
    ) -> Option<Punctuated> {
        if corrected.text.is_empty() {
            return None;
        }
        let punctuated = match self.mark_timing {
            MarkTiming::Deferred => {
                let mut punctuated = self.sentences.punctuate_with(
                    corrected.text.into(),
                    corrected.attachment,
                    boundary_before,
                    ending,
                );
                // The next segment may still join this one, so the space
                // before a word after the caret waits for the end.
                if punctuated.spacing.ending == Ending::Spaced {
                    punctuated.spacing.ending = Ending::Open;
                }
                punctuated
            }
            MarkTiming::AsDecoded => match mark {
                Some(mark) => owed(format!("{mark} {}", corrected.text), Ending::Spaced),
                None => Punctuated {
                    text: corrected.text,
                    spacing: Spacing {
                        attachment: corrected.attachment,
                        ending: Ending::Spaced,
                        ..Spacing::default()
                    },
                },
            },
        };
        Some(self.keep(punctuated))
    }

    fn keep(&mut self, punctuated: Punctuated) -> Punctuated {
        let spaced =
            Caret::between(&self.text, "").insert_with(&punctuated.text, punctuated.spacing);
        self.text.push_str(&spaced);
        punctuated
    }
}

/// `text` that opens with a mark owed to the text before it.
fn owed(text: String, ending: Ending) -> Punctuated {
    Punctuated {
        text,
        spacing: Spacing {
            lead: Lead::DeferredEnding,
            ending,
            ..Spacing::default()
        },
    }
}

/// How a segment's closing mark is typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkTiming {
    /// Held until the next segment shows whether the sentence ended there,
    /// for segments decoded as they stream.
    Deferred,
    /// As the recognizer wrote it, for segments of one decode of the whole
    /// recording.
    AsDecoded,
}

/// What a dictation still owed once nothing follows: its deferred words, then
/// its closing mark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEnd {
    pub words: Option<Punctuated>,
    pub mark: Option<Punctuated>,
    /// Everything typed, these included.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedEnd {
    pub words: Option<Sourced>,
    pub mark: Option<Sourced>,
    /// The full text already includes `words` and `mark`.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sourced {
    pub punctuated: Punctuated,
    sources: Sources,
}

#[cfg(feature = "latency-bench")]
impl Sourced {
    /// Finalized word indices in order. Empty for a closing mark that came with
    /// no word.
    pub fn sources(&self) -> &[u32] {
        self.sources.ordinals()
    }

    /// True when each input word has one source in order. Correction can still
    /// join words.
    pub fn pairs_per_word(&self) -> bool {
        self.sources.pairs_per_word()
    }
}

fn joined(first: Sourced, next: Sourced) -> Sourced {
    let Sourced {
        punctuated: first,
        mut sources,
    } = first;
    // Spacing reads only the text just before the caret, which `first` ends.
    let next_text =
        Caret::between(&first.text, "").insert_with(&next.punctuated.text, next.punctuated.spacing);
    sources.join(&next.sources);
    Sourced {
        punctuated: Punctuated {
            text: first.text + &next_text,
            spacing: Spacing {
                attachment: first.spacing.attachment,
                lead: first.spacing.lead,
                ending: next.punctuated.spacing.ending,
            },
        },
        sources,
    }
}

#[cfg(feature = "latency-bench")]
struct Pass(Option<Vec<u32>>);

#[cfg(feature = "latency-bench")]
impl Pass {
    fn start(words: impl Iterator<Item = u32>) -> Self {
        if !marks::is_enabled() {
            return Self(None);
        }
        let words: Vec<u32> = words.collect();
        marks::correction_started(&words);
        Self(Some(words))
    }

    fn end(self, held: Option<&[u32]>) {
        let Some(words) = self.0 else {
            return;
        };
        marks::correction_ended(&words);
        if let Some(held) = held {
            marks::held(held);
        }
    }
}

/// What sits before a streamed segment typed after `typed`. It is
/// [`Preceding::SentenceEnd`] when `boundary_before` says a sentence
/// ended, or when it is unknown and `sentences` holds back a closing mark.
fn preceding<'a>(
    typed: &'a str,
    sentences: &SentenceEnds,
    boundary_before: SentenceBoundary,
    after_symbol: bool,
) -> Preceding<'a> {
    if typed.is_empty() {
        Preceding::Start
    } else if sentences.reads_on(boundary_before) {
        if after_symbol {
            Preceding::AfterSymbol(typed)
        } else {
            Preceding::Text(typed)
        }
    } else {
        Preceding::SentenceEnd
    }
}

enum Vocabulary<'a> {
    Borrowed(&'a VocabularyMatcher),
    Shared(Arc<VocabularyMatcher>),
}

impl Deref for Vocabulary<'_> {
    type Target = VocabularyMatcher;

    fn deref(&self) -> &VocabularyMatcher {
        match self {
            Self::Borrowed(vocabulary) => vocabulary,
            Self::Shared(vocabulary) => vocabulary,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use rstest::rstest;

    #[cfg(feature = "latency-bench")]
    use super::super::super::Ordinals;
    use super::super::vocabulary::{PersonalRules, Term};
    use super::*;

    fn boundary(sentence_ended_before: Option<bool>) -> HeardBoundary {
        match sentence_ended_before {
            None => HeardBoundary::Unknown,
            Some(false) => HeardBoundary::GoesOn,
            Some(true) => HeardBoundary::Ended,
        }
    }

    fn typed(corrector: &mut SegmentCorrector<'_>, segment: &str, ended: Option<bool>) -> String {
        corrector
            .push(segment, &boundary(ended))
            .map(|punctuated| punctuated.text)
            .unwrap_or_default()
    }

    #[test]
    fn deferred_words_read_as_they_would_type_without_changing_what_types() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(
            typed(&mut corrector, "open user underscore", None),
            "open user"
        );
        assert_eq!(corrector.deferred_words().as_deref(), Some("underscore"));
        assert_eq!(corrector.deferred_words().as_deref(), Some("underscore"));

        assert_eq!(typed(&mut corrector, "id", None), "_id");
        assert_eq!(corrector.deferred_words(), None);
    }

    #[test]
    fn deferred_words_never_show_a_closing_mark_that_may_drop() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(typed(&mut corrector, "We should.", None), "We should");
        assert_eq!(typed(&mut corrector, "twenty.", Some(true)), "");

        assert_eq!(corrector.deferred_words().as_deref(), Some("20"));
        let end = corrector.finish();
        assert_eq!(end.words.unwrap().text, ". 20");
    }

    fn substitutions(pairs: &[(&str, &str)]) -> VocabularyMatcher {
        let learned = pairs
            .iter()
            .map(|&(spoken, spelling)| (spoken.into(), spelling.into()))
            .collect();
        VocabularyMatcher::compile(&[], PersonalRules::new(vec![], learned)).unwrap()
    }

    fn after_pause(
        vocabulary: &VocabularyMatcher,
        first: &str,
        next: &str,
        before: &HeardBoundary,
    ) -> String {
        let mut corrector = SegmentCorrector::new(vocabulary);
        let _ = corrector.push(first, &HeardBoundary::Unknown);
        let _ = corrector.release_paused();
        let _ = corrector.push(next, before);
        corrector.finish().text
    }

    #[test]
    fn a_period_left_after_expanding_a_time_can_still_drop() {
        let vocabulary = VocabularyMatcher::default();
        assert_eq!(
            after_pause(
                &vocabulary,
                "at three p.m.",
                "we left",
                &HeardBoundary::GoesOn
            ),
            "at 3 PM we left"
        );
    }

    #[rstest]
    #[case::decoded("endpoint", "example.org", "endpoint.", "example.org", "example.org.")]
    #[case::shared(
        "endpoint",
        "example.org.",
        "endpoint.",
        "example.org.",
        "example.org."
    )]
    #[case::claimed(
        "endpoint.",
        "example.org.",
        "endpoint.",
        "example.org.",
        "example.org."
    )]
    #[case::replaced("endpoint.", "example.org", "endpoint.", "example.org", "example.org")]
    #[case::with_question(
        "endpoint",
        "example.org.",
        "endpoint?",
        "example.org.",
        "example.org.?"
    )]
    #[case::exclamation("endpoint", "Yahoo!", "endpoint", "Yahoo!", "Yahoo!")]
    #[case::persian_claimed("کی؟", "چه وقت؟", "کی؟", "چه وقت؟", "چه وقت؟")]
    #[case::persian_shared("کی", "چه وقت؟", "کی؟", "چه وقت؟", "چه وقت؟")]
    fn a_learned_form_decides_which_mark_can_be_taken_back(
        #[case] spoken: &str,
        #[case] spelling: &str,
        #[case] heard: &str,
        #[case] continuing: &str,
        #[case] otherwise: &str,
    ) {
        let vocabulary = substitutions(&[(spoken, spelling)]);
        for before in [
            HeardBoundary::GoesOn,
            HeardBoundary::between(heard, Some("as")),
        ] {
            let expected = if before == HeardBoundary::GoesOn {
                continuing
            } else {
                otherwise
            };
            assert_eq!(
                after_pause(&vocabulary, &format!("use {heard}"), "as written", &before),
                format!("use {expected} as written")
            );
        }
    }

    #[test]
    fn a_correction_without_the_final_dot_does_not_decide_its_ownership() {
        let vocabulary = substitutions(&[("degree", "a"), ("a.c", "source")]);
        assert_eq!(
            streamed(
                &[("degree Pharm.D.", None), ("student", Some(false))],
                &vocabulary,
                Writing::Commands,
            ),
            "a Pharm.D. student"
        );
        assert_eq!(
            streamed(
                &[("use a.c.", None), ("now", Some(false))],
                &vocabulary,
                Writing::Commands,
            ),
            "use source. now"
        );
    }

    #[test]
    fn a_project_spelling_keeps_its_mark_before_a_competing_longer_form() {
        let terms = [Term {
            canonical: "Route.".into(),
            priority: 1,
        }];
        let rules = PersonalRules::new(vec![], vec![("route alias".into(), "Elsewhere".into())]);
        let vocabulary = VocabularyMatcher::compile(&terms, rules).unwrap();
        assert_eq!(
            streamed(
                &[("use route.", None), ("alias", Some(false))],
                &vocabulary,
                Writing::Commands,
            ),
            "use Route. alias"
        );
    }

    #[test]
    fn closing_delimiters_leave_exactly_one_mark_on_a_learned_spelling() {
        let vocabulary = substitutions(&[
            ("endpoint.", "example.org."),
            ("alias", "alias.org."),
            ("yahoo!", "Yahoo!"),
        ]);
        let heard = "(see endpoint.) [alias.] \"yahoo!\" ‘alias.’ endpoint.test";
        let expected = "(see example.org.) [alias.org.] \"Yahoo!\" ‘alias.org.’ endpoint.test";
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), expected);
        assert_eq!(vocabulary.correct(heard).as_deref(), Some(expected));
    }

    #[test]
    fn a_learned_form_ending_in_a_persian_question_mark_requires_a_word_boundary() {
        let vocabulary = substitutions(&[("کی؟", "چه وقت؟")]);
        let heard = "«کی؟» یکی؟ کی؟بعد کی؟؟ کی؟ بگو کی؟";
        let expected = "«چه وقت؟» یکی؟ کی؟بعد کی؟؟ چه وقت؟ بگو چه وقت؟";
        assert_eq!(whole(heard, &vocabulary, Writing::Prose), expected);
        assert_eq!(
            vocabulary.correct_segment(heard),
            (Some(expected.into()), SentenceBoundary::Ended)
        );
    }

    #[test]
    fn a_continuation_cannot_erase_part_of_a_learned_form_before_it_is_applied() {
        let vocabulary =
            substitutions(&[("endpoint.", "example.org."), ("endpoint alias", "alias")]);
        assert_eq!(
            streamed(
                &[("use endpoint.", None), ("as written", Some(false))],
                &vocabulary,
                Writing::Commands,
            ),
            "use example.org. as written"
        );
    }

    #[rstest]
    #[case("use endpoint")]
    #[case("use endpoint.")]
    fn a_deferred_spelling_shows_its_literal_period_before_release(#[case] heard: &str) {
        let vocabulary = substitutions(&[
            ("endpoint", "example.org."),
            ("endpoint alias", "alias.org."),
        ]);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let _ = corrector.push(heard, &HeardBoundary::Unknown);
        assert_eq!(corrector.deferred_words().as_deref(), Some("example.org."));
        assert_eq!(corrector.finish().text, "use example.org.");
        assert_eq!(
            streamed(
                &[(heard, None), ("alias", Some(false))],
                &vocabulary,
                Writing::Commands,
            ),
            "use alias.org."
        );
    }

    #[test]
    fn a_segment_with_nothing_to_type_leaves_the_owed_mark_owed() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(typed(&mut corrector, "We should.", None), "We should");

        assert_eq!(corrector.push("", &HeardBoundary::Ended), None);
        assert_eq!(corrector.push("twenty", &HeardBoundary::Ended), None);

        let end = corrector.finish();
        assert_eq!(end.words.map(|words| words.text).as_deref(), Some(". 20"));
        assert_eq!(end.mark, None);
        assert_eq!(end.text, "We should. 20");
    }

    #[test]
    fn a_streamed_segment_leaves_its_end_open() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let open_src = corrector.push("open src", &HeardBoundary::Unknown).unwrap();
        assert_eq!(open_src.spacing.ending, Ending::Open);
        let end = corrector.finish();
        assert_eq!(end.text, "open src");
    }

    #[test]
    fn segments_as_decoded_keep_their_marks() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::keeping_marks(&vocabulary);
        let should = corrector
            .push("We should.", &HeardBoundary::GoesOn)
            .unwrap();
        assert_eq!(should.text, "We should.");
        assert_eq!(should.spacing.ending, Ending::Spaced);
        assert_eq!(typed(&mut corrector, "Ship it.", Some(false)), "Ship it.");
        let end = corrector.finish();
        assert_eq!(end.mark, None);
        assert_eq!(end.text, "We should. Ship it.");
    }

    #[test]
    fn held_words_type_after_a_pause_after_the_text_before_them() {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(typed(&mut corrector, "it is twenty", None), "it is");
        assert!(corrector.is_holding());
        assert_eq!(corrector.text(), "it is");

        let twenty = corrector.release_paused().unwrap();

        assert_eq!(twenty.text, "20");
        assert!(!corrector.is_holding());
        assert_eq!(corrector.finish().text, "it is 20");
    }

    #[test]
    fn the_writing_decides_a_slash_after_a_plain_word() {
        let vocabulary = VocabularyMatcher::default();
        let mut prose = SegmentCorrector::new(&vocabulary).with_writing(Writing::Prose);
        let mut commands = SegmentCorrector::new(&vocabulary);
        for corrector in [&mut prose, &mut commands] {
            let _ = corrector.push("and forward slash or", &HeardBoundary::Unknown);
        }
        assert_eq!(prose.finish().text, "and/or");
        assert_eq!(commands.finish().text, "and /or");
    }

    #[rstest]
    #[case::priority("auto", "Fehler P", "0", "Fehler P0")]
    #[case::german_preposition("de-DE", "P 1", "am Montag", "P1 am Montag")]
    #[case::version("de", "installiere V", "2.4", "installiere v2.4")]
    #[case::unit_after_digits("auto", "P 4", "GB", "P 4 GB")]
    #[case::spoken_word("nl", "P", "zero", "P zero")]
    fn written_names_across_segments(
        #[case] language: &str,
        #[case] first: &str,
        #[case] second: &str,
        #[case] expected: &str,
    ) {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector =
            SegmentCorrector::new(&vocabulary).with_language(language.parse().unwrap());
        for part in [first, second] {
            let _ = corrector.push(part, &HeardBoundary::Unknown);
        }
        assert_eq!(corrector.finish().text, expected);
    }

    #[rstest]
    #[case::dutch("nl")]
    #[case::detected("auto")]
    fn a_language_other_than_english_holds_no_english_number_word(#[case] language: &str) {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector =
            SegmentCorrector::new(&vocabulary).with_language(language.parse().unwrap());
        assert_eq!(typed(&mut corrector, "dat is ten", None), "dat is ten");
        assert!(!corrector.is_holding());
    }

    #[test]
    fn a_period_decoded_after_its_word_was_typed_still_reaches_the_text() {
        let vocabulary = VocabularyMatcher::default();
        let mut plain = SegmentCorrector::new(&vocabulary);
        let _ = plain.push("it works", &HeardBoundary::Unknown);
        let _ = plain.push("But why", &HeardBoundary::between("Works.", Some("But")));
        assert_eq!(plain.finish().text, "it works. But why");
        // Deferred words go out first, and the mark follows them.
        let mut held = SegmentCorrector::new(&vocabulary);
        let _ = held.push("it is twenty", &HeardBoundary::Unknown);
        let _ = held.push("Then go", &HeardBoundary::between("twenty.", Some("Then")));
        assert_eq!(held.finish().text, "it is 20. Then go");
    }

    #[test]
    fn a_mark_decoded_on_a_word_that_was_not_the_last_pushed_is_not_typed() {
        let vocabulary = VocabularyMatcher::default();
        let late = HeardBoundary::between("stop!", Some("And"));
        let mut dropped = SegmentCorrector::new(&vocabulary);
        let _ = dropped.push("I said", &HeardBoundary::Unknown);
        let _ = dropped.push("And left", &late);
        assert_eq!(dropped.finish().text, "I said And left");
        // A segment with no words left is not the last word either.
        let mut emptied = SegmentCorrector::new(&vocabulary);
        let _ = emptied.push("please stop", &HeardBoundary::Unknown);
        let _ = emptied.push("", &HeardBoundary::GoesOn);
        let _ = emptied.push("And left", &HeardBoundary::between("um!", Some("And")));
        assert_eq!(emptied.finish().text, "please stop And left");
        // A word spelled nearly the same is another word.
        let mut respelled = SegmentCorrector::new(&vocabulary);
        let _ = respelled.push("We'll", &HeardBoundary::Unknown);
        let _ = respelled.push("see", &HeardBoundary::between("Well.", Some("see")));
        assert_eq!(respelled.finish().text, "We'll see");
        // Deferred words are still the last pushed once they go out.
        let mut held = SegmentCorrector::new(&vocabulary);
        let _ = held.push("it is twenty", &HeardBoundary::Unknown);
        let _ = held.push("Then go", &late);
        assert_eq!(held.finish().text, "it is 20 Then go");
    }

    #[rstest]
    #[case::in_one_sentence(Some(false), "HTTPS now")]
    #[case::before_a_sentence_end(Some(true), "HTTP S now")]
    fn held_letters_go_on_only_within_their_sentence(
        #[case] sentence_ended_before: Option<bool>,
        #[case] typed: &str,
    ) {
        let vocabulary = listing(&[]);
        let mut corrector = SegmentCorrector::new(&vocabulary).with_writing(Writing::Commands);
        let _ = corrector.push("use H T T P", &HeardBoundary::Unknown);

        let next = corrector
            .push("S now", &boundary(sentence_ended_before))
            .unwrap();

        assert_eq!(next.text, typed);
    }

    #[rstest]
    #[case::in_one_sentence(Some(false), "enable LongCode failed")]
    #[case::before_a_sentence_end(Some(true), "enable ShortCode Mode failed")]
    fn a_held_form_goes_on_only_within_its_sentence(
        #[case] sentence_ended_before: Option<bool>,
        #[case] typed: &str,
    ) {
        let learned = vec![
            ("m r i".into(), "ShortCode".into()),
            ("m r i mode".into(), "LongCode".into()),
        ];
        let rules = PersonalRules::new(vec!["MR".into()], learned);
        let vocabulary = VocabularyMatcher::compile(&[], rules).unwrap();
        let pieces = [
            ("enable M R I", None),
            ("Mode failed", sentence_ended_before),
        ];

        assert_eq!(streamed(&pieces, &vocabulary, Writing::Commands), typed);
    }

    /// Each piece is one segment, corrected after what the stream typed.
    pub(in super::super) fn streamed(
        pieces: &[(&str, Option<bool>)],
        vocabulary: &VocabularyMatcher,
        writing: Writing,
    ) -> String {
        let mut corrector = SegmentCorrector::new(vocabulary).with_writing(writing);
        for (piece, sentence_ended_before) in pieces {
            let _ = corrector.push(piece, &boundary(*sentence_ended_before));
        }
        corrector.finish().text
    }

    /// What the whole text types in one go.
    fn whole(heard: &str, vocabulary: &VocabularyMatcher, writing: Writing) -> String {
        vocabulary
            .correct_spoken(heard, writing)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::underscore(&[("user", None), ("underscore", None), ("id", None)], "user_id")]
    #[case::keeps_casing(&[("User", None), ("underscore", None), ("ID", None)], "User_ID")]
    #[case::symbol_ends_a_segment(&[("user underscore", None), ("id and more", None)], "user_id and more")]
    #[case::symbol_opens_a_segment(&[("user", None), ("underscore id and more", None)], "user_id and more")]
    #[case::chain(&[("max underscore", None), ("retry underscore", None), ("count", None)], "max_retry_count")]
    #[case::after_a_hyphenated_word(&[("aria-stt", None), ("hyphen", None), ("test", None)], "aria-stt-test")]
    #[case::mark_after_the_symbol(&[("User underscore.", None), ("ID.", Some(false))], "User_ID.")]
    #[case::number_after_an_opening_hyphen(&[("utf", None), ("hyphen sixteen", None)], "utf-16")]
    #[case::digits_around_a_hyphen(&[("3", None), ("hyphen", None), ("5", None)], "3-5")]
    #[case::hyphen_chain(&[("en hyphen us", None), ("hyphen posix", None)], "en-us-posix")]
    #[case::slash_opens_a_segment(&[("src", None), ("forward slash main", None)], "src/main")]
    #[case::backslash_alone(&[("c", None), ("backslash", None), ("windows", None)], "c\\windows")]
    #[case::backslash_said_apart(&[("c back", None), ("slash windows", None)], "c\\windows")]
    #[case::symbol_opens_the_dictation(&[("forward slash", None), ("conf", None)], "/conf")]
    #[case::repeated_symbol_split(&[("forward slash", None), ("forward slash conf", None)], "//conf")]
    #[case::listed_run_split(&[("Backslash, backslash,", None), ("confidence.", None)], "\\\\confidence.")]
    #[case::long_join_holds_only_its_deferred_end(&[("a underscore b underscore c underscore d underscore e underscore twenty", None), ("one", None)], "a_b_c_d_e_21")]
    fn joins_across_segments(#[case] pieces: &[(&str, Option<bool>)], #[case] typed: &str) {
        assert_eq!(
            streamed(pieces, &VocabularyMatcher::default(), Writing::Commands),
            typed
        );
    }

    #[rstest]
    #[case::compound(&[("twenty", None), ("one", None), ("apples", None)], "21 apples")]
    #[case::decimal(&[("two", None), ("point", None), ("five", None)], "2.5")]
    #[case::hundreds_with_and(&[("one hundred and", None), ("five", None)], "105")]
    #[case::and_before_an_ordinal(&[("fifty and", None), ("second", None)], "fifty and second")]
    #[case::unit_after_a_number(&[("costs five", None), ("dollars", None)], "costs $5")]
    #[case::press_ends_on_a_number(&[("it is twenty", None), ("one.", Some(false))], "it is 21.")]
    #[case::symbol_before_a_number(&[("user underscore twenty", None), ("one", None)], "user_21")]
    #[case::mark_after_a_held_number(&[("Twenty.", None), ("One apples.", Some(false))], "21 apples.")]
    #[case::cents_after_dollars(&[("it costs five dollars", None), ("and fifty cents", None)], "it costs $5.50")]
    #[case::cents_right_after_dollars(&[("five dollars", None), ("fifty", None), ("cents", None)], "$5.50")]
    #[case::bracket_before_a_number(&[("(twenty", None), ("one)", None)], "(21)")]
    #[case::digit_words_around_a_symbol(&[("version two", None), ("dot", None), ("five", None)], "version 2.5")]
    #[case::joined_version_tail(&[("V", None), ("one", Some(false)), ("dot five", Some(false)), (".5", Some(false))], "v1.5.5")]
    #[case::joined_decimal_tail(&[("version two", None), (".5 now", Some(false))], "version 2.5 now")]
    #[case::digits_go_on_after_a_symbol(&[("thirty dot one", None), ("zero zero", None)], "30.100")]
    #[case::digits_split_around_a_symbol(&[("three", None), ("dot one", None), ("four", None)], "3.14")]
    #[case::hyphen_before_a_number(&[("utf hyphen", None), ("sixteen", None)], "utf-16")]
    #[case::hyphen_before_a_split_number(&[("version hyphen twenty", None), ("five", None)], "version-25")]
    #[case::year(&[("in twenty", None), ("fifteen", None)], "in 2015")]
    #[case::year_split_after_oh(&[("twenty oh", None), ("five", None)], "2005")]
    #[case::digit_words(&[("nine five", None), ("five", None)], "955")]
    #[case::time(&[("at nine fifty five", None), ("pm", None)], "at 9:55 PM")]
    #[case::date(&[("on March", None), ("fifth", None)], "on March 5")]
    #[case::date_and_year(&[("March fifth", None), ("twenty fifteen", None)], "March 5, 2015")]
    fn writes_numbers_across_segments(
        #[case] pieces: &[(&str, Option<bool>)],
        #[case] typed: &str,
    ) {
        assert_eq!(
            streamed(pieces, &VocabularyMatcher::default(), Writing::Commands),
            typed
        );
    }

    #[rstest]
    #[case::ordinary_words(&[("turn", None), ("left now", None)], "turn left now")]
    #[case::press_ends_on_back(&[("go", None), ("back", None)], "go back")]
    #[case::back_goes_on_without_a_slash(&[("go back", None), ("a little", None)], "go back a little")]
    #[case::press_ends_on_a_symbol(&[("user", None), ("underscore.", None)], "user underscore.")]
    #[case::sentence_ended_after_the_symbol(&[("the dot.", None), ("Then we rest.", Some(true))], "the dot. Then we rest.")]
    #[case::unread_cut_after_the_symbol(&[("the dot.", None), ("Then we rest.", None)], "the dot. Then we rest.")]
    #[case::word_before_ends_a_sentence(&[("Done.", None), ("hyphen", None), ("of the word", None)], "Done. hyphen of the word")]
    #[case::digit_word_in_prose(&[("no", None), ("one", None), ("knows", None)], "no one knows")]
    #[case::sentence_ended_after_a_number(&[("twenty.", None), ("One more.", Some(true))], "20. One more.")]
    #[case::ellipsis_after_a_number(&[("I have twenty...", None), ("or so", Some(false))], "I have 20... or so")]
    #[case::symbol_after_a_number_run_with_no_written_form(&[("hundred", None), ("twelve hyphen", None)], "hundred twelve hyphen")]
    #[case::symbol_after_a_number_and_its_ordinal(&[("apples", None), ("twelve second hyphen", None)], "apples twelve second hyphen")]
    #[case::year_before_dollars(&[("nineteen ninety nine", None), ("dollars", None)], "nineteen ninety nine dollars")]
    #[case::month_before_words(&[("the end of March", None), ("and then", None)], "the end of March and then")]
    fn leaves_unjoined_across_segments(
        #[case] pieces: &[(&str, Option<bool>)],
        #[case] typed: &str,
    ) {
        assert_eq!(
            streamed(pieces, &VocabularyMatcher::default(), Writing::Commands),
            typed
        );
    }

    #[rstest]
    #[case::symbol_after_a_spoken_form(&["s three underscore", "bucket"], "s3_bucket")]
    #[case::number_after_a_spoken_form(&["upgrade d b two twenty", "five times"], "upgrade db2 25 times")]
    #[case::number_after_a_term(&["area fifty one twenty", "five"], "area fifty one 25")]
    fn words_after_a_term_or_spoken_form_are_still_held(
        #[case] pieces: &[&str],
        #[case] typed: &str,
    ) {
        let term = Term {
            canonical: "Area Fifty One".to_owned(),
            priority: 0,
        };
        let personal = PersonalRules::new(vec!["s3".into(), "db2".into()], vec![]);
        let vocabulary = VocabularyMatcher::compile(&[term], personal).unwrap();
        let pieces: Vec<_> = pieces.iter().map(|piece| (*piece, None)).collect();
        assert_eq!(streamed(&pieces, &vocabulary, Writing::Commands), typed);
    }

    /// Every way to cut each sentence into segments.
    #[rstest]
    #[case("it costs twenty five dollars and fifty cents today")]
    #[case("pay nine dollars and one cent now")]
    #[case("version two point five is out")]
    #[case("version two point four point zero is out")]
    #[case("version two .5 now")]
    #[case("V one dot five .5")]
    #[case("it is a P zero bug")]
    #[case("use V two point four point zero now")]
    #[case("add five gigabytes now")]
    #[case("watch in four K now")]
    #[case("an MP three file now")]
    #[case("open (MP three) today")]
    #[case("use “MP three” now")]
    #[case("listen to MP three oh please")]
    #[case("an E two E test now")]
    #[case("log in with two F A now")]
    #[case("T E C two")]
    #[case("she sent the MP three hundred letters")]
    #[case("add three D N S records")]
    #[case("I make sixty eight K a year")]
    #[case("the P 10 gigabytes disk")]
    #[case("pay the MP 4 dollars")]
    #[case("play the MP 3 dot 5 now")]
    #[case("the reading is three dot five G")]
    #[case("open movie dot four K dot mov")]
    #[case("we need twenty four K nine officers")]
    #[case("row 24 four K")]
    #[case("the file is MP three, hyphen two")]
    #[case("recording dot mp three oh I mean mp four")]
    #[case("T E two E four")]
    #[case("call user underscore id twenty one times")]
    #[case("max underscore retry underscore count is one hundred and five")]
    #[case("no one knows the twenty second rule")]
    #[case("about two million people or five percent")]
    #[case("file dot twenty one dot txt")]
    #[case("one two three go")]
    #[case("a hundred and fifty people came")]
    #[case("zero point five percent of five dollars")]
    #[case("in twenty oh five and nineteen ninety nine")]
    #[case("room nine five five at ten oh five")]
    #[case("meet at nine fifty five pm or three am")]
    #[case("on March twenty first twenty fifteen and June five")]
    #[case("pay two thousand four hundred dollars and five cents now")]
    #[case("open press dot rs now")]
    #[case("open press dot r s now")]
    #[case("open index dot h t m l now")]
    #[case("open app dot t s x now")]
    #[case("open press dot R S now")]
    #[case("archive dot tar dot gz is ready")]
    #[case("open http_client.r s now")]
    #[case("Rscript analysis.R S now")]
    #[case("go to www dot example.com now")]
    #[case("unpack archive dot tar.gz now")]
    #[case("open app dot config dot g r a p h q l now")]
    #[case("open x dot b dot c dot s q l i t x now")]
    #[case("open 2026 dot 11 dot csv now")]
    #[case("open 2026 dot eleven dot c s v")]
    #[case("open v2 dot five dot c s v now")]
    #[case("open app dot test dot ts dot j s o n now")]
    #[case("download report hyphen 2026 dot draft dot pdf")]
    #[case("open report hyphen two thousand and twenty six dot summary dot pdf")]
    #[case("open data underscore twenty one dot s q l i t e")]
    #[case("open service hyphen two dot api dot integration dot test dot ts")]
    #[case("five five dot c c")]
    #[case("open x dot b dot c dot s q l i t e now")]
    #[case("dot env is missing")]
    #[case("dot r s files only")]
    #[case("give me the dot dot dot okay")]
    #[case("the dot com bubble burst")]
    #[case("a red dot appeared on screen")]
    #[case("add a dot r s file")]
    #[case("watch the red dot go dark")]
    #[case("version two dot one dot three is out")]
    #[case("connect the dot, dot the i")]
    #[case("I have three dot md files now")]
    #[case("only dot pdf files are allowed")]
    #[case("open part underscore 2 dot rs now")]
    #[case("open vite dot config dot ts now")]
    #[case("open vite dot config dot t s now")]
    #[case("open app dot spec dot config dot t s now")]
    #[case("visit oxford dot ac dot uk today")]
    #[case("compile the sqlite3.c C source file")]
    #[case("go to www dot example dot com now")]
    #[case("visit example dot co dot uk today")]
    #[case("email first dot last now")]
    #[case("dot env dot local is missing")]
    #[case("open v2 dot five now")]
    #[case("the red dot a I mean the blue one")]
    #[case("use the V two A P I today")]
    #[case("pay vendor P two million")]
    #[case("see section P two forward slash four")]
    #[case("use V two dot five now")]
    #[case("open notes dot V two dot md")]
    #[case("pay P two dot five now")]
    #[case("use V thirteen dot five now")]
    #[case("bump (V two dot five) now")]
    #[case("say V eight dot five forward slash ten")]
    #[case("save V two forward slash four K dot mov now")]
    #[case("roll V two back, slash four items")]
    #[case("run V two dot forward slash 2 dot sh")]
    fn any_split_types_what_the_whole_text_would(#[case] heard: &str) {
        assert_any_split_types_the_whole(heard, &VocabularyMatcher::default(), Writing::Commands);
    }

    /// Listed words whose spoken forms span words, hold a number word, or
    /// begin another listed word's forms.
    #[rstest]
    #[case("detect db 1 is that")]
    #[case("run d b one now")]
    #[case("the db 1 backup is up")]
    #[case("use i eighteen n now")]
    #[case("open aria dot toml now")]
    #[case("install V one dot two dot three now")]
    fn any_split_types_a_spoken_form_whole(#[case] heard: &str) {
        let vocabulary = listing(&["db1", "db1-backup", "i18n", "Aria", "v1.2.3"]);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case::already_joined("open cargo.toml now", "open Cargo.toml now")]
    #[case::mixed_case("open (Cargo.Toml).", "open (Cargo.toml).")]
    #[case::lowercase_name("open \"Press.RS\" now", "open \"press.rs\" now")]
    #[case::multiple_dots("use app.CONFIG.ts", "use App.Config.ts")]
    #[case::suffix_spelled("open cargo dot t o m l now", "open Cargo.toml now")]
    #[case::in_brackets("open (cargo dot toml) now", "open (Cargo.toml) now")]
    #[case::in_quotes("open \"cargo dot toml\" now", "open \"Cargo.toml\" now")]
    #[case::suffix_spelled_in_brackets("(cargo dot t o m l) now", "(Cargo.toml) now")]
    #[case::suffix_spelled_after_parts("open app dot config dot t s now", "open App.Config.ts now")]
    #[case::everyday_suffix("open main dot go now", "open Main.go now")]
    #[case::after_a_function_word("open about dot html now", "open About.html now")]
    #[case::spelled_after_a_function_word("open about dot h t m l now", "open About.html now")]
    #[case::before_another_suffix("open about dot html dot bak now", "open About.html.bak now")]
    #[case::before_another_symbol("open main dot go hyphen old now", "open Main.go-old now")]
    fn any_split_types_a_listed_name_in_its_spelling(#[case] heard: &str, #[case] typed: &str) {
        let names = [
            "Cargo.toml",
            "App.Config.ts",
            "press.rs",
            "Main.go",
            "About.html",
        ];
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            assert_eq!(whole(heard, &vocabulary, Writing::Commands), typed);
            assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
        }
    }

    #[rstest]
    #[case::by_its_name("use v one dot five now", "use v1.5 now")]
    #[case::as_a_decimal_point("use v one point five now", "use v1.5 now")]
    #[case::left_unsaid("use v one five now", "use v one five now")]
    #[case::with_no_name("use c twenty now", "use c 20 now")]
    fn a_listed_name_types_only_with_its_symbol_said(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary = listing(&["v1.5", "c++20"]);
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), typed);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn a_listed_decimal_leaves_the_number_and_unit_together() {
        let vocabulary = listing(&["2.5"]);
        let heard = "two point five dollars";
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), "$2.50");
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn any_split_types_a_listed_name_beside_a_shorter_listed_name() {
        let names = ["cargo", "Cargo.toml"];
        let heard = "open cargo dot t o m l now";
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            assert_eq!(
                whole(heard, &vocabulary, Writing::Commands),
                "open Cargo.toml now"
            );
            assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
        }
    }

    #[rstest]
    #[case::beside_its_name(&["red dot go", "red.go"], "Watch the Red dot go dark")]
    #[case::opening_on_the_symbol(&["dot product", ".product"], "Dot product notation matters")]
    #[case::ending_on_the_symbol(&["polka dot", "polka.rs"], "a polka dot rs file")]
    #[case::after_a_word_that_holds_a_symbol(&["dark-mode dot com"], "use dark-mode dot com now")]
    #[case::with_every_word(&["dot com bubble", "example.com"], "the example dot com bubble burst")]
    #[case::beside_numbers(&["one dot two dot three"], "say one dot two dot three now")]
    #[case::decimal_in_a_phrase(&[".5 to .9"], "range two .5 to .9")]
    #[case::decimal_with_a_spoken_form(&[".5 release"], "version two .5 release")]
    #[case::overlapping_another_phrase(
        &["red dot com report", "report dot com two"],
        "red dot com report dot com two"
    )]
    #[case::holding_a_built_in_word(&["My Studio Four K"], "say My Studio Four K now")]
    #[case::ending_inside_a_built_in_word(&["My Grid Four"], "see My Grid Four K settings")]
    #[case::holding_a_known_name(&["Plan P Three"], "use the Plan P Three today")]
    #[case::in_guillemets(&["Plan P Three"], "use the «Plan P Three» today")]
    #[case::before_a_persian_comma(&["Plan P Three"], "use the Plan P Three، today")]
    #[case::ending_on_a_letter_of_a_known_name(&["Plan Q"], "we tried Plan Q three times")]
    #[case::holding_a_known_name_in_brackets(&["Project (V One)"], "open Project (V One) now")]
    #[case::opening_on_a_number(&["Three Rivers"], "use plan P Three Rivers today")]
    #[case::after_a_built_in_word_its_capital_keeps_as_said(&["Q and A"], "B two B Q and A")]
    #[case::overlapping_another_phrase_of_numbers(
        &["one dot two dot three dot four", "three dot four dot five dot six"],
        "one dot two dot three dot four dot five dot six"
    )]
    fn any_split_keeps_a_listed_phrase_as_said(#[case] listed: &[&str], #[case] heard: &str) {
        let vocabulary = listing(listed);
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), heard);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case::alone(&["dot com bubble"], "Visit example dot com", "Visit example.com")]
    #[case::beside_a_listed_name(
        &["dot com bubble", "example.com"],
        "Visit example dot com now",
        "Visit example.com now"
    )]
    fn any_split_joins_past_a_listed_phrase_cut_short(
        #[case] listed: &[&str],
        #[case] heard: &str,
        #[case] typed: &str,
    ) {
        let vocabulary = listing(listed);
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), typed);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn any_split_leaves_the_dot_of_a_name_longer_than_the_hold() {
        let names = ["my_app_config.sqlite"];
        let heard = "open my underscore app underscore config dot s q l i t e";
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            assert_eq!(
                whole(heard, &vocabulary, Writing::Commands),
                "open my_app_config dot s q l i t e"
            );
            assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
        }
    }

    #[test]
    fn a_period_opening_a_segment_joins_the_word_it_makes_a_listed_name_with() {
        let names = ["about.html"];
        let pieces = [("open about", None), (".html now", None)];
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            assert_eq!(
                streamed(&pieces, &vocabulary, Writing::Commands),
                "open about.html now"
            );
        }
    }

    #[rstest]
    #[case::suffix_that_begins_a_name("open vite dot config dot ts now")]
    #[case::letter_that_begins_a_name("open x dot b dot c dot t s x now")]
    #[case::letter_after_one_dot("open app dot t s x")]
    fn any_split_types_a_dotted_name_whole_beside_a_listed_name(#[case] heard: &str) {
        let names = ["ts-node", "X.B.C.tsx"];
        for vocabulary in [VocabularyMatcher::new(names).unwrap(), listing(&names)] {
            assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
        }
    }

    #[test]
    fn any_split_types_a_merged_word_whole() {
        let vocabulary = listing(&["PostgreSQL"]);
        assert_any_split_types_the_whole("use postgre sql now", &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case("open test_aria", "open test_aria")]
    #[case("open src/aria", "open src/aria")]
    #[case("open file dot aria", "open file.aria")]
    #[case("say my aria", "say Alias")]
    #[case("an éclair", "an éclair")]
    fn fuzzy_holds_respect_the_words_other_steps_read(#[case] heard: &str, #[case] expected: &str) {
        let project = Term {
            canonical: "file.aria".into(),
            priority: 1,
        };
        let personal = PersonalRules::new(
            vec!["Aria".into(), "Clair".into(), "Alias".into()],
            vec![("my aria".into(), "Alias".into())],
        );
        let vocabulary = VocabularyMatcher::compile(&[project], personal).unwrap();
        assert_eq!(
            streamed(&[(heard, None)], &vocabulary, Writing::Commands),
            expected
        );
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case(&["open kubernets", "dot yaml"], "open kubernets.yaml")]
    #[case(&["use postgre sql", "dot conf"], "use postgre sql.conf")]
    fn a_fuzzy_word_at_segment_end_may_join_a_symbol(
        #[case] segments: &[&str],
        #[case] expected: &str,
    ) {
        let vocabulary = listing(&["PostgreSQL", "Kubernetes"]);
        let pieces: Vec<_> = segments.iter().map(|s| (*s, None)).collect();
        assert_eq!(streamed(&pieces, &vocabulary, Writing::Commands), expected);
    }

    #[rstest]
    #[case("pass --flag='id' then ask for id", "pass --flag='id' then ask for ID")]
    #[case("set title=\"id\" or say 'id'", "set title=\"id\" or say 'ID'")]
    #[case(
        "set x='server id' then open kubernets",
        "set x='server id' then open Kubernetes"
    )]
    #[case("set x=\"id and kubernets\" now", "set x=\"id and kubernets\" now")]
    #[case(r#"x="use \"id\" and id" then id"#, r#"x="use \"id\" and id" then ID"#)]
    #[case(
        "x='twenty one user underscore id' and twenty one",
        "x='twenty one user underscore id' and 21"
    )]
    fn quoted_assignment_values_keep_their_words(#[case] heard: &str, #[case] expected: &str) {
        let vocabulary = listing(&["ID", "Kubernetes"]);
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), expected);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn quote_protection_does_not_claim_a_pause_period() {
        let vocabulary = substitutions(&[("hello.", "elsewhere.")]);
        for pause in [false, true] {
            let mut corrector = SegmentCorrector::new(&vocabulary);
            let _ = corrector.push("set x='hello.", &HeardBoundary::Unknown);
            if pause {
                let _ = corrector.release_paused();
            }
            let _ = corrector.push("world'", &HeardBoundary::GoesOn);
            assert_eq!(corrector.finish().text, "set x='hello world'");
        }
    }

    #[test]
    fn an_unclosed_assignment_preserves_just_its_first_word() {
        let vocabulary = listing(&["ID", "Kubernetes"]);
        let heard = "set x='id then ask for id and kubernets";
        let expected = "set x='id then ask for ID and Kubernetes";
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), expected);
        assert_eq!(vocabulary.correct(heard).as_deref(), Some(expected));
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
        let next = vocabulary
            .correct_spoken_after(
                "for id and kubernets",
                Preceding::Text("set x='id then ask"),
                Writing::Commands,
                &Language::ENGLISH,
            )
            .unwrap();
        assert_eq!(next.text, "for ID and Kubernetes");
    }

    #[test]
    fn written_values_survive_project_and_personal_correction() {
        let terms = [Term {
            canonical: "file.aria".into(),
            priority: 1,
        }];
        let personal = PersonalRules::new(vec!["ID".into()], vec![("aye dee".into(), "ID".into())]);
        let vocabulary = VocabularyMatcher::compile(&terms, personal).unwrap();
        let heard = "x='file dot aria aye dee' then file dot aria aye dee";
        let expected = "x='file dot aria aye dee' then file.aria ID";
        assert_eq!(vocabulary.correct(heard).as_deref(), Some(expected));
        assert_eq!(whole(heard, &vocabulary, Writing::Commands), expected);
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn any_split_beside_a_personal_rule_types_a_suffix_whole() {
        let personal = PersonalRules::new(vec![], vec![("teh".into(), "the".into())]);
        let vocabulary = VocabularyMatcher::compile(&[], personal).unwrap();
        let heard = "open teh press dot r s now";
        assert_eq!(
            whole(heard, &vocabulary, Writing::Commands),
            "open the press.rs now"
        );
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case::three_dots(&["give me the dot", "dot dot okay"], "give me the...okay")]
    #[case::plain_words(&["give me the dot", "is missing"], "give me the dot is missing")]
    #[case::suffix(&["open press dot", "rs now"], "open press.rs now")]
    #[case::suffix_letter_by_letter(&["open press dot", "r", "s now"], "open press.rs now")]
    fn a_dot_ending_a_segment_waits_for_the_next(#[case] pieces: &[&str], #[case] typed: &str) {
        let vocabulary = VocabularyMatcher::new(["press.rs"]).unwrap();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let first = corrector.push(pieces[0], &HeardBoundary::Unknown).unwrap();
        assert!(!first.text.contains("dot") && !first.text.contains('.'));
        for piece in &pieces[1..] {
            let _ = corrector.push(piece, &HeardBoundary::Unknown);
        }
        assert_eq!(corrector.finish().text, typed);
    }

    #[rstest]
    #[case::decimal(&["the temperature is 3", ".5"], "the temperature is 3.5")]
    #[case::site_name(&["go to example", ".com now"], "go to example.com now")]
    #[case::numbered_name(&["open report2", ".pdf"], "open report2.pdf")]
    #[case::after_a_function_word(&["The file ends with", ".rs"], "The file ends with .rs")]
    #[case::after_a_count(&["there are 2", ".env files"], "there are 2 .env files")]
    #[case::after_the_word_dot(&["Add a dot", ".rs file"], "Add a dot .rs file")]
    fn a_period_opening_a_segment_joins_only_a_name_or_a_number(
        #[case] pieces: &[&str],
        #[case] typed: &str,
    ) {
        let pieces: Vec<_> = pieces.iter().map(|piece| (*piece, None)).collect();
        assert_eq!(
            streamed(&pieces, &VocabularyMatcher::default(), Writing::Commands),
            typed
        );
    }

    #[rstest]
    #[case::path("src/", "src/cargo.toml")]
    #[case::flag("--", "--cargo.toml")]
    #[case::handle("@", "@cargo.toml")]
    #[case::call("src/cache(", "src/cache(cargo.toml")]
    fn a_segment_break_does_not_start_a_filename(#[case] first: &str, #[case] expected: &str) {
        let vocabulary = listing(&["Cargo.toml"]);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let _ = corrector.push(first, &HeardBoundary::Unknown);
        let _ = corrector.push("cargo.toml", &HeardBoundary::GoesOn);
        assert_eq!(corrector.text(), expected);
        assert_eq!(corrector.finish().text, expected);
    }

    #[test]
    fn a_split_opening_bracket_still_allows_a_filename() {
        let vocabulary = listing(&["Cargo.toml"]);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let _ = corrector.push("open (", &HeardBoundary::Unknown);
        let _ = corrector.push("cargo.toml", &HeardBoundary::GoesOn);
        assert!(corrector.release_paused().is_none());
        assert_eq!(corrector.finish().text, "open (Cargo.toml");
    }

    #[test]
    fn a_pause_respects_a_project_claim_added_while_holding_a_filename() {
        let vocabulary = listing(&["Cargo.toml"]);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(typed(&mut corrector, "open cargo.toml", None), "open");
        let project = [Term {
            canonical: "cargo.toml".into(),
            priority: 1,
        }];
        let personal = PersonalRules::new(vec!["Cargo.toml".into()], vec![]);
        let refreshed = VocabularyMatcher::compile(&project, personal).unwrap();
        corrector.set_vocabulary(Arc::new(refreshed));

        assert_eq!(corrector.release_paused().unwrap().text, "cargo.toml");
        assert_eq!(corrector.finish().text, "open cargo.toml");
    }

    #[rstest]
    #[case::suffix("open cargo.toml", "dot bak", "open cargo.toml.bak")]
    #[case::path("open cargo.toml", "forward slash test", "open cargo.toml/test")]
    #[case::hyphen("open cargo.toml", "hyphen old", "open cargo.toml-old")]
    #[case::provisional_mark("open cargo.toml?", "dot bak", "open cargo.toml.bak")]
    #[case::literal_period("open cargo.toml.", "hyphen old", "open Cargo.toml. hyphen old")]
    #[case::literal("use readme.md", ".bak", "use readme.md.bak")]
    #[case::word("use readme.md", "now", "use README.md now")]
    fn a_pause_does_not_settle_filename_case(
        #[case] first: &str,
        #[case] next: &str,
        #[case] expected: &str,
    ) {
        let vocabulary = listing(&["Cargo.toml", "README.md"]);
        assert_eq!(
            after_pause(&vocabulary, first, next, &HeardBoundary::GoesOn),
            expected
        );
    }

    #[test]
    fn finishing_after_a_pause_restores_the_listed_filename() {
        let vocabulary = listing(&["My_App.py"]);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        let _ = corrector.push("run my_app.PY", &HeardBoundary::Unknown);
        assert!(corrector.release_paused().is_none());
        assert_eq!(corrector.text(), "run");
        assert_eq!(corrector.finish().text, "run My_App.py");
    }

    #[rstest]
    #[case::dotfile(".ENV", &[".env", ".env.local"])]
    #[case::dotted_stem(".ENV.local", &[".env.local", ".env.local.bak"])]
    #[case::accented_stem("café.TXT", &["Café.txt", "Café.txt.bak"])]
    fn a_pause_releases_a_name_that_cannot_change_case(
        #[case] heard: &str,
        #[case] names: &[&str],
    ) {
        let vocabulary = listing(names);
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert!(corrector.push(heard, &HeardBoundary::Unknown).is_none());
        assert_eq!(corrector.release_paused().unwrap().text, heard);
        assert_eq!(corrector.finish().text, heard);
    }

    #[rstest]
    #[case::a_dot("give me the dot", "give me the", "dot")]
    #[case::a_dot_and_a_letter("open press dot r", "open press", "dot r")]
    fn a_pause_types_a_held_dot_as_a_word(
        #[case] heard: &str,
        #[case] typed: &str,
        #[case] held: &str,
    ) {
        let vocabulary = VocabularyMatcher::default();
        let mut corrector = SegmentCorrector::new(&vocabulary);
        assert_eq!(
            corrector.push(heard, &HeardBoundary::Unknown).unwrap().text,
            typed
        );

        let released = corrector.release_paused().unwrap();

        assert_eq!(released.text, held);
        assert_eq!(corrector.finish().text, heard);
    }

    pub(in super::super) fn listing(words: &[&str]) -> VocabularyMatcher {
        let listed = words.iter().map(|word| (*word).to_owned()).collect();
        VocabularyMatcher::compile(&[], PersonalRules::new(listed, vec![])).unwrap()
    }

    /// Cuts `heard` before any of its words, in every combination.
    fn assert_any_split_types_the_whole(
        heard: &str,
        vocabulary: &VocabularyMatcher,
        writing: Writing,
    ) {
        let whole = whole(heard, vocabulary, writing);
        let words: Vec<&str> = heard.split(' ').collect();
        for cuts in 1u32..1 << (words.len() - 1) {
            let mut pieces = vec![words[0].to_owned()];
            for (at, word) in words.iter().enumerate().skip(1) {
                match cuts >> (at - 1) & 1 {
                    1 => pieces.push((*word).to_owned()),
                    _ => {
                        let last = pieces.last_mut().unwrap();
                        last.push(' ');
                        last.push_str(word);
                    }
                }
            }
            let pieces: Vec<(&str, Option<bool>)> =
                pieces.iter().map(|piece| (piece.as_str(), None)).collect();
            assert_eq!(streamed(&pieces, vocabulary, writing), whole, "{pieces:?}");
        }
    }

    #[rstest]
    #[case::number_before_a_name_said_apart("version two back slash five")]
    #[case::repeated_name_said_apart("c back slash back slash server")]
    #[case::listed_with_commas("x forward slash, forward slash, y")]
    #[case::run_before_a_join("dot dot forward slash src forward slash main")]
    #[case::run_opens_the_dictation("hyphen hyphen verbose now")]
    #[case::comma_inside_a_name("hyphen back, slash, b")]
    #[case::name_after_a_comma("x, back slash y")]
    #[case::name_after_a_symbol("x dot back slash")]
    #[case::name_after_an_opening_symbol("dot back slash x")]
    #[case::name_after_a_line_break("x\nback slash y")]
    #[case::flag_after_a_word("git commit hyphen hyphen amend now")]
    #[case::flag_after_a_comma("then, hyphen hyphen verbose")]
    #[case::path_from_here("run dot forward slash build now")]
    #[case::path_from_the_parent("cd dot dot forward slash src forward slash main")]
    #[case::flag_after_a_number("version two hyphen hyphen all")]
    #[case::slash_between_words("open src forward slash main now")]
    #[case::slash_last("cd into src forward slash")]
    #[case::slash_opens_the_dictation("forward slash conf now")]
    #[case::slash_after_a_comma("path, forward slash usr now")]
    #[case::slash_before_a_number("open twenty four forward slash seven now")]
    #[case::slash_after_an_english_word("run forward slash review now")]
    #[case::slash_after_a_contraction("let's forward slash review now")]
    #[case::run_said_last("go up dot dot forward slash")]
    #[case::slash_after_a_hyphenated_word("re-run forward slash test now")]
    #[case::slash_after_a_typographic_apostrophe("it’s forward slash x now")]
    #[case::slash_after_a_spoken_compound("build hyphen tools forward slash main now")]
    #[case::slash_after_a_spoken_compound_of_a_path("user underscore id forward slash x now")]
    #[case::slash_after_an_opening_symbol("dot local forward slash share now")]
    #[case::slash_after_digits_said_one_by_one("open two five oh forward slash report now")]
    #[case::slash_after_a_run_ending_a_sentence("type dot forward slash? run forward slash help")]
    fn any_split_around_a_name_of_several_words_types_the_whole(#[case] heard: &str) {
        assert_any_split_types_the_whole(heard, &VocabularyMatcher::default(), Writing::Commands);
    }

    #[rstest]
    #[case::pair_of_words("read and forward slash or write now")]
    #[case::branch("push origin forward slash main now")]
    #[case::after_a_comma("done, forward slash review now")]
    fn any_split_in_prose_types_the_whole(#[case] heard: &str) {
        assert_any_split_types_the_whole(heard, &VocabularyMatcher::default(), Writing::Prose);
    }

    #[test]
    fn any_split_after_a_term_of_several_words_types_the_whole() {
        let vocabulary = listing(&["S3 Bucket"]);
        let heard = "open s three bucket forward slash report";
        assert_eq!(
            whole(heard, &vocabulary, Writing::Commands),
            "open S3 Bucket /report"
        );
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[rstest]
    #[case::form_naming_a_listed_run("it was hyphen hyphen frankly", ("hyphen hyphen", "—"))]
    #[case::form_naming_a_run_between_words("wait dot dot dot okay", ("dot dot dot", "…"))]
    #[case::form_opening_the_dictation("dot net is great", ("dot net", ".NET"))]
    #[case::form_opening_the_dictation_before_a_symbol("dot net underscore id", ("dot net", ".NET"))]
    #[case::form_opening_on_a_symbol_after_a_word("use dot net now", ("dot net", ".NET"))]
    #[case::form_begun_inside_a_name("x slash back slash now", ("slash command", "/command"))]
    #[case::form_begun_inside_an_opening_name("slash back slash now", ("slash command", "/command"))]
    fn any_split_around_a_form_on_symbol_words_types_the_whole(
        #[case] heard: &str,
        #[case] learned: (&str, &str),
    ) {
        let learned = vec![(learned.0.to_owned(), learned.1.to_owned())];
        let vocabulary =
            VocabularyMatcher::compile(&[], PersonalRules::new(vec![], learned)).unwrap();
        assert_any_split_types_the_whole(heard, &vocabulary, Writing::Commands);
    }

    #[test]
    fn a_form_waiting_on_its_symbol_is_held_whole() {
        let learned = vec![("tilde dot".to_owned(), "~.".to_owned())];
        let vocabulary =
            VocabularyMatcher::compile(&[], PersonalRules::new(vec![], learned)).unwrap();
        assert_eq!(
            streamed(&[("cd tilde dot", None)], &vocabulary, Writing::Commands),
            "cd ~."
        );
        assert_eq!(
            streamed(
                &[("cd tilde dot", None), ("bashrc", None)],
                &vocabulary,
                Writing::Commands
            ),
            whole("cd tilde dot bashrc", &vocabulary, Writing::Commands)
        );
    }

    #[test]
    fn a_symbol_after_a_term_that_cannot_join_is_not_held() {
        let vocabulary = VocabularyMatcher::new(["New York"]).unwrap();
        let heard = "visit new york dot five six";
        assert_eq!(
            streamed(
                &[("visit new york dot five", None), ("six", None)],
                &vocabulary,
                Writing::Commands
            ),
            whole(heard, &vocabulary, Writing::Commands)
        );
    }

    /// The fuzzy pass fixes the word typed before a join that the next
    /// segment completes, where the whole text keeps it inside the join.
    #[test]
    fn a_fuzzy_fix_beside_a_held_join_applies() {
        let vocabulary = listing(&["Kubernetes"]);
        assert_eq!(
            streamed(
                &[("kubernets underscore twenty", None), ("one", None)],
                &vocabulary,
                Writing::Commands
            ),
            "Kubernetes_21"
        );
    }

    /// A vocabulary whose term, spoken form and learned forms sit beside
    /// numbers and symbols.
    pub(in super::super) fn crowded() -> VocabularyMatcher {
        let learned = [
            ("tilde dot", "~."),
            ("dot com", ".com"),
            ("see sharp dot", "C#."),
            ("twelve dot", "T."),
            ("fifty underscore", "L_"),
        ]
        .map(|(spoken, typed)| (spoken.to_owned(), typed.to_owned()));
        let personal = PersonalRules::new(vec!["db2".into()], learned.to_vec());
        let term = Term {
            canonical: "New York".to_owned(),
            priority: 0,
        };
        VocabularyMatcher::compile(&[term], personal).unwrap()
    }

    #[rstest]
    #[case::form_whose_start_the_cut_settles_into_a_join(&["fifty hyphen zero twelve dot"])]
    #[case::form_beside_a_join(&["x", "new dot nine fifty underscore"])]
    #[case::form_after_a_symbol(&["foo", "underscore tilde dot", "bashrc"])]
    #[case::form_inside_a_join_more_speech_undoes(&["cd tilde dot five", "dollars"])]
    #[case::hyphen_after_a_symbol_that_cannot_join(&["the end, underscore", "hyphen twenty"])]
    #[case::form_after_a_symbol_that_cannot_join(&["underscore dot", "com"])]
    #[case::unfinished_form(&["use see sharp", "dot"])]
    #[case::number_before_a_symbol_a_form_may_open(&["com two dot", "ten"])]
    fn a_held_form_or_symbol_types_what_the_whole_text_would(#[case] pieces: &[&str]) {
        let vocabulary = crowded();
        let heard = pieces.join(" ");
        let pieces: Vec<_> = pieces.iter().map(|piece| (*piece, None)).collect();
        assert_eq!(
            streamed(&pieces, &vocabulary, Writing::Commands),
            whole(&heard, &vocabulary, Writing::Commands)
        );
    }

    /// Every two-segment cut outside a term or spoken form types what the
    /// whole text would. A cut inside one, or right after "new york", is the
    /// open issue of terms split across segments.
    #[rstest]
    #[case("visit new york dot five six")]
    #[case("cd tilde dot bashrc now")]
    #[case("run d b two twenty five times")]
    #[case("see sharp dot net or dot com sites")]
    fn any_cut_beside_a_term_or_form_types_what_the_whole_text_would(#[case] heard: &str) {
        let vocabulary = crowded();
        let units: [&[&str]; 5] = [
            &["new", "york"],
            &["d", "b", "two"],
            &["tilde", "dot"],
            &["see", "sharp", "dot"],
            &["dot", "com"],
        ];
        let words: Vec<&str> = heard.split(' ').collect();
        let splits_a_unit = |cut: usize| {
            units.iter().any(|unit| {
                (0..=words.len().saturating_sub(unit.len())).any(|at| {
                    words[at..at + unit.len()] == **unit && at < cut && cut < at + unit.len()
                })
            })
        };
        let whole = whole(heard, &vocabulary, Writing::Commands);
        for cut in (1..words.len()).filter(|cut| !splits_a_unit(*cut)) {
            if words[..cut].ends_with(&["new", "york"]) {
                continue;
            }
            let pieces = [words[..cut].join(" "), words[cut..].join(" ")];
            let pieces: Vec<_> = pieces.iter().map(|piece| (piece.as_str(), None)).collect();
            assert_eq!(
                streamed(&pieces, &vocabulary, Writing::Commands),
                whole,
                "{pieces:?}"
            );
        }
    }

    /// Known: a symbol opening a segment joins the last word typed, though
    /// the whole text keeps a term's words together and doesn't join.
    #[test]
    fn a_symbol_opening_a_segment_joins_the_last_word_of_a_term() {
        let pieces = [("visit new york", None), ("underscore five", None)];
        assert_eq!(
            streamed(&pieces, &crowded(), Writing::Commands),
            "visit new york_five"
        );
    }

    pub(in super::super) fn names() -> VocabularyMatcher {
        let terms = ["aria-kit", "AppDelegate.swift"].map(|canonical| Term {
            canonical: canonical.to_owned(),
            priority: 1,
        });
        let pair = vec![("arya".to_owned(), "aria".to_owned())];
        VocabularyMatcher::compile(&terms, PersonalRules::new(vec![], pair)).unwrap()
    }

    #[rstest]
    #[case("open aria dash kit now")]
    #[case("open aria hyphen kit now")]
    #[case("open app delegate dot swift now")]
    #[case::through_a_pair("open arya hyphen kit now")]
    fn any_split_types_a_name_whole(#[case] heard: &str) {
        assert_any_split_types_the_whole(heard, &names(), Writing::Commands);
    }

    #[rstest]
    #[case::capitalized(&[("Aria", None), ("hyphen kit", None)], "aria-kit")]
    #[case::marks(&[("Open Aria.", None), ("Hyphen kit now.", Some(false))], "Open aria-kit now.")]
    fn a_name_joins_across_cased_segments(
        #[case] pieces: &[(&str, Option<bool>)],
        #[case] typed: &str,
    ) {
        assert_eq!(streamed(pieces, &names(), Writing::Commands), typed);
    }

    /// Every phrase of four words from a small set, cut every way. The
    /// set holds what a dotted name is made of, and a word that begins a
    /// listed name, which waits on its own.
    #[test]
    fn any_split_of_any_short_dot_phrase_types_the_whole() {
        let said = ["the", "app", "dot", "config", "ts", "t", "s"];
        let vocabulary = listing(&["ts-node", "App.Config.ts"]);
        for phrase in 0..said.len().pow(4) {
            let words = [0, 1, 2, 3].map(|place| said[phrase / said.len().pow(place) % said.len()]);
            assert_any_split_types_the_whole(&words.join(" "), &vocabulary, Writing::Commands);
        }
    }

    #[cfg(feature = "latency-bench")]
    #[rstest]
    #[case::case_only("Open user underscore", &[0, 1], &[2], true)]
    #[case::other_words_as_many("close user underscore", &[0, 1, 2], &[0, 1, 2], false)]
    fn only_words_kept_one_for_one_split_their_sources(
        #[case] rewritten: &str,
        #[case] typed: &[u32],
        #[case] held: &[u32],
        #[case] per_word: bool,
    ) {
        let vocabulary = VocabularyMatcher::default();
        let mut decoded = TranscriptSegment::new("open user underscore", None).unwrap();
        Ordinals::default().number(&mut decoded);
        let mut layered = decoded.clone();
        layered.rewrite(rewritten);
        for (segment, text) in [(&layered, layered.as_str()), (&decoded, rewritten)] {
            let mut corrector = SegmentCorrector::new(&vocabulary);
            let pushed = corrector.push_sourced(segment, text).unwrap();
            assert_eq!(
                (pushed.sources(), pushed.pairs_per_word()),
                (typed, per_word)
            );
            let held_words = corrector.finish_sourced().words.unwrap();
            assert_eq!(
                (held_words.sources(), held_words.pairs_per_word()),
                (held, per_word)
            );
        }
    }

    #[test]
    fn streamed_hesitations_follow_mark_timing_language_pauses_and_dropped_words() {
        let vocabulary = VocabularyMatcher::default();

        let mut as_decoded = SegmentCorrector::keeping_marks(&vocabulary).without_hesitations();
        let _ = as_decoded.push("room 5.", &HeardBoundary::Unknown);
        let _ = as_decoded.push("mm is free", &HeardBoundary::GoesOn);
        assert_eq!(as_decoded.finish().text, "room 5. is free");

        let mut unknown_closed = SegmentCorrector::new(&vocabulary).without_hesitations();
        let _ = unknown_closed.push("room 5.", &HeardBoundary::Unknown);
        let _ = unknown_closed.push("mm is free", &HeardBoundary::Unknown);
        assert_eq!(unknown_closed.finish().text, "room 5. is free");

        let mut german = SegmentCorrector::new(&vocabulary)
            .with_language("de".parse().unwrap())
            .without_hesitations();
        let _ = german.push("um fünf", &HeardBoundary::Unknown);
        assert_eq!(german.finish().text, "um fünf");

        let mut paused = SegmentCorrector::new(&vocabulary).without_hesitations();
        let _ = paused.push("it is 5", &HeardBoundary::Unknown);
        let _ = paused.release_paused();
        let _ = paused.push("mm okay", &HeardBoundary::Unknown);
        assert_eq!(paused.finish().text, "it is 5 okay");

        let mut dropped = SegmentCorrector::new(&vocabulary).without_hesitations();
        let first = TranscriptSegment::new("it is 5", None).unwrap();
        let second = TranscriptSegment::new("mm okay", None)
            .unwrap()
            .with_dropped_words(DroppedWords::Before);
        let _ = dropped.push_sourced(&first, first.as_str());
        let _ = dropped.push_sourced(&second, second.as_str());
        assert_eq!(dropped.finish().text, "it is 5 okay");

        let mut capitalized = SegmentCorrector::new(&vocabulary).without_hesitations();
        let _ = capitalized.push("Er,", &HeardBoundary::Unknown);
        let _ = capitalized.push("fine", &HeardBoundary::GoesOnAfterComma);
        assert_eq!(capitalized.finish().text, "Fine");
    }

    #[cfg(feature = "latency-bench")]
    #[test]
    fn a_pass_keeps_its_words_only_while_marks_are_kept() {
        assert!(Pass::start([1, 2].into_iter()).0.is_none());
        let keeping = crate::marks::Keeping::new(tracing::Level::DEBUG);
        let kept = tracing::subscriber::with_default(keeping, || Pass::start([1, 2].into_iter()).0);
        assert_eq!(kept, Some(vec![1, 2]));
    }
}
