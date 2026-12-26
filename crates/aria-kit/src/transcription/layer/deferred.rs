use super::super::sentences::{RepeatEnd, SentenceBoundary, goes_on};
use super::super::spacing::{Attachment, Caret, Ending, Spacing};
use super::super::{DroppedWords, Sources};
use super::correction::{CorrectionMode, CutContext, PhraseEdges, Preceding};
use super::repeats::{AfterText, Scan, StreamedRepeats, Unscanned};
use super::{VocabularyMatcher, letters, symbols};

/// A segment that would defer more words than this types them, which bounds
/// the delay. A step reads no join across more words than this, so a stream
/// types what the whole text does.
pub(super) const MAX_DEFERRED_WORDS: usize = 8;

/// Holds a segment's last words while the next segment may still change
/// them: a spoken symbol it may join, a number it may go on, a name it may
/// complete, a fragment it may merge into a listed word, a quoted
/// assignment its closing quote may complete, letters that may still spell
/// an acronym or a suffix, the parts of a name that may still reach a
/// suffix, or words that may start over the ones before them.
///
/// Streaming can split "user underscore id", "twenty one" or "aria hyphen
/// kit" across segments. Correct what [`defer`](Self::defer) releases with
/// [`VocabularyMatcher::correct_spoken_after`], after the text already typed.
///
/// Who decides what:
///
/// - Each step of [`VocabularyMatcher::correct_spoken`] decides what it claims,
///   which of its words more speech may still change, and which spans a cut
///   must not split. A step defers its words as it claims them or in
///   `Step::defer`, and the hold follows it.
/// - [`StreamedRepeats`] drops words said again before any step reads them,
///   and defers the ones more speech may show to repeat.
/// - The vocabulary defers the start of a name typed in its own spelling.
/// - `DeferredWords` holds the deferred words a segment ends on, at most
///   `MAX_DEFERRED_WORDS`, and releases them ahead of the next segment.
/// - `sentences::goes_on` decides whether a closing mark drops, for a
///   segment's end and for deferred words alike.
/// - The caller decides when deferred words go out with nothing after them,
///   with [`finish`](Self::finish).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DeferredWords {
    deferred: Option<Deferred>,
    repeats: StreamedRepeats,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Deferred {
    words: String,
    /// Bytes at the start belonging to a listed phrase that began in released text.
    phrase_prefix: usize,
    /// How the decode heard the word before the first deferred word.
    boundary_before: SentenceBoundary,
    /// Bytes at the start already scanned for repeats.
    scanned: usize,
    waits_through_pause: bool,
    sources: Sources,
}

impl Deferred {
    fn into_undeferred(self) -> Undeferred {
        Undeferred {
            text: self.words,
            phrase_edges: PhraseEdges::prefix(self.phrase_prefix),
            boundary_before: self.boundary_before,
            repeat_end: None,
            sources: self.sources,
        }
    }
}

/// Text a stream can type now, once [`DeferredWords`] has taken its share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Undeferred {
    pub(super) text: String,
    pub(super) phrase_edges: PhraseEdges,
    /// How the decode heard the word before `text`. Words deferred from an
    /// earlier segment keep that segment's reading.
    pub(super) boundary_before: SentenceBoundary,
    /// How a dropped repeat of the last word typed ended. That word now owes
    /// the same ending.
    pub(super) repeat_end: Option<RepeatEnd>,
    pub(super) sources: Sources,
}

impl DeferredWords {
    pub(super) fn record_dropped(&mut self, dropped_words: DroppedWords) {
        self.repeats.record_dropped(dropped_words);
    }

    /// Releases the deferred words and `text`, minus the words at its end that
    /// the next segment may still change. The steps of
    /// [`VocabularyMatcher::correct_spoken`] and [`StreamedRepeats`] say which
    /// those are: each defers its own words. Repeats drop first. The deferred
    /// words keep their closing mark unless `boundary_before` says the
    /// sentence goes on.
    ///
    /// `before` gives what the released text is typed after, from whether
    /// a sentence ended before it. The steps read the text after it, as
    /// the correction will.
    #[must_use = "deferred words are owed to the transcript"]
    pub(super) fn defer<'t>(
        &mut self,
        text: &str,
        sources: Sources,
        boundary_before: SentenceBoundary,
        mode: &CorrectionMode,
        vocabulary: &VocabularyMatcher,
        before: impl FnOnce(SentenceBoundary) -> Preceding<'t>,
    ) -> Undeferred {
        if mode.drops_repeats() {
            self.repeats
                .record_boundary(boundary_before, self.is_deferring());
        }
        // A segment with no words, as when it was all fillers, changes nothing deferred.
        if text.trim().is_empty() {
            return Undeferred {
                text: String::new(),
                phrase_edges: PhraseEdges::default(),
                boundary_before,
                repeat_end: None,
                sources: Sources::default(),
            };
        }
        let from = self
            .deferred
            .as_ref()
            .map_or(0, |deferred| deferred.scanned);
        let (mut undeferred, joined_at) = self.release(text, sources, boundary_before, vocabulary);
        let unscanned = Unscanned {
            from,
            joined_at: Some(joined_at),
        };
        let scan = self.drop_repeats(&mut undeferred, unscanned, AfterText::MoreSpeech, mode);
        let undeferred = self.keep_back(undeferred, scan, mode, vocabulary, before);
        if mode.drops_repeats() {
            self.repeats.record(&undeferred.text);
        }
        undeferred
    }

    fn keep_back<'t>(
        &mut self,
        mut undeferred: Undeferred,
        scan: Option<Scan>,
        mode: &CorrectionMode,
        vocabulary: &VocabularyMatcher,
        before: impl FnOnce(SentenceBoundary) -> Preceding<'t>,
    ) -> Undeferred {
        if undeferred.text.is_empty() {
            return undeferred;
        }
        let unmarked = vocabulary.without_sentence_mark(&undeferred.text);
        let waits_from = scan.and_then(|scan| scan.waits_from);
        let from = vocabulary.spoken_deferred_from(
            unmarked,
            CutContext {
                before: before(undeferred.boundary_before),
                max_words: MAX_DEFERRED_WORDS,
                mode,
                edges: undeferred.phrase_edges,
                waits_from,
            },
        );
        let (rest, deferred) = undeferred.text.split_at(from);
        if from == unmarked.len() || deferred.split_whitespace().count() > MAX_DEFERRED_WORDS {
            return undeferred;
        }
        let rest = rest.trim_end();
        let (edges, phrase_prefix) =
            undeferred
                .phrase_edges
                .split(&undeferred.text, from, vocabulary);
        #[cfg(feature = "latency-bench")]
        let deferred_sources = {
            let typed_words = rest.split_whitespace().count();
            undeferred.sources.split_off(
                typed_words,
                typed_words + deferred.split_whitespace().count(),
            )
        };
        #[cfg(not(feature = "latency-bench"))]
        let deferred_sources = Sources::default();
        self.deferred = Some(Deferred {
            words: deferred.to_owned(),
            phrase_prefix,
            boundary_before: match rest {
                "" => undeferred.boundary_before,
                rest => SentenceBoundary::after(rest),
            },
            scanned: waits_from.map_or(deferred.len(), |waits_from| waits_from - from),
            waits_through_pause: scan.is_some_and(|scan| scan.waits_through_pause),
            sources: deferred_sources,
        });
        undeferred.text.truncate(rest.len());
        undeferred.phrase_edges = edges;
        undeferred
    }

    pub(super) fn is_deferring(&self) -> bool {
        self.deferred.is_some()
    }

    #[cfg(feature = "latency-bench")]
    pub(super) fn deferred_sources(&self) -> Option<&[u32]> {
        self.deferred
            .as_ref()
            .map(|deferred| deferred.sources.ordinals())
    }

    /// Releases the deferred words after a pause, unless they end on a named
    /// slash or backslash, letters, a filename whose case still depends
    /// on whether the next word joins it, or a word said twice that may be meant.
    /// Those wait for the next word, as "dot dot forward slash" waits to
    /// type `../src`, "C I" waits to see if "think" follows, and "I know that
    /// that" waits for "is".
    ///
    /// Unless a word said twice waits, nothing said after the pause counts as a
    /// repeat of the words before it. By then the person may have moved the
    /// caret or taken words back.
    #[must_use = "deferred words are owed to the transcript"]
    pub(super) fn release_paused(
        &mut self,
        mode: &CorrectionMode,
        vocabulary: &VocabularyMatcher,
        typed: &str,
    ) -> Option<Undeferred> {
        if self
            .deferred
            .as_ref()
            .is_some_and(|deferred| deferred.waits_through_pause)
        {
            return None;
        }
        self.repeats.record_break();
        let waits = self.deferred.as_ref().is_some_and(|deferred| {
            let words = vocabulary.without_sentence_mark(&deferred.words);
            symbols::ends_on_named_slash(words)
                || letters::ends_on_a_letter_word(words, vocabulary)
                || vocabulary.ends_on_filename_case_change(words, typed)
        });
        if waits {
            return None;
        }
        self.finish(mode)
    }

    /// Releases the deferred words once nothing follows.
    #[must_use = "deferred words are owed to the transcript"]
    pub(super) fn finish(&mut self, mode: &CorrectionMode) -> Option<Undeferred> {
        let deferred = self.deferred.take()?;
        let unscanned = Unscanned {
            from: deferred.scanned,
            joined_at: None,
        };
        let mut undeferred = deferred.into_undeferred();
        self.drop_repeats(&mut undeferred, unscanned, AfterText::Nothing, mode);
        if mode.drops_repeats() {
            self.repeats.record(&undeferred.text);
        }
        Some(undeferred)
    }

    pub(super) fn peek_finish(&self, mode: &CorrectionMode) -> Option<Undeferred> {
        self.is_deferring()
            .then(|| self.clone().finish(mode))
            .flatten()
    }

    fn drop_repeats(
        &mut self,
        undeferred: &mut Undeferred,
        unscanned: Unscanned,
        after: AfterText,
        mode: &CorrectionMode,
    ) -> Option<Scan> {
        if !mode.drops_repeats() {
            return None;
        }
        let scan = self.repeats.scan(&mut undeferred.text, unscanned, after);
        if let Some(dropped) = scan.dropped {
            undeferred.phrase_edges = undeferred.phrase_edges.after_drop(dropped.at);
            undeferred.sources.merge();
            undeferred.repeat_end = dropped.end;
            if let Some(RepeatEnd::Mark(_)) = dropped.end {
                undeferred.boundary_before = SentenceBoundary::Ended;
            }
        }
        Some(scan)
    }

    /// The deferred words, then `text`. The result keeps the deferred words'
    /// sentence reading. The deferred words drop their closing mark when `text`
    /// goes on with their sentence. Also returns the byte where `text` joined
    /// them.
    fn release(
        &mut self,
        text: &str,
        sources: Sources,
        boundary_before: SentenceBoundary,
        vocabulary: &VocabularyMatcher,
    ) -> (Undeferred, usize) {
        let Some(deferred) = self.deferred.take() else {
            let undeferred = Undeferred {
                text: text.to_owned(),
                phrase_edges: PhraseEdges::default(),
                boundary_before,
                repeat_end: None,
                sources,
            };
            return (undeferred, 0);
        };
        let words = if goes_on(boundary_before) {
            vocabulary.without_sentence_mark(&deferred.words)
        } else {
            &deferred.words
        };
        let mut joined_sources = deferred.sources;
        joined_sources.join(&sources);
        let undeferred = Undeferred {
            text: joined(words, text, vocabulary),
            phrase_edges: PhraseEdges::prefix(deferred.phrase_prefix.min(words.len())),
            boundary_before: deferred.boundary_before,
            repeat_end: None,
            sources: joined_sources,
        };
        (undeferred, words.len())
    }
}

fn joined(deferred: &str, text: &str, vocabulary: &VocabularyMatcher) -> String {
    let last_deferred = deferred.split_whitespace().next_back();
    let attachment =
        match symbols::period_opens_a_word(last_deferred, text, text, vocabulary, || {
            vocabulary.starts_with_phrase(text, true)
        }) {
            true => Attachment::Spaced,
            false => Attachment::Auto,
        };
    let spacing = Spacing {
        attachment,
        ending: Ending::Open,
        ..Spacing::default()
    };
    let mut joined = deferred.to_owned();
    joined.push_str(&Caret::between(deferred, "").insert_with(text, spacing));
    joined
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::super::Attachment;
    use super::super::Writing;
    use super::super::corrector::tests::{crowded, listing, names, streamed};
    use super::*;

    /// Holds `text` with nothing typed before it, written as commands.
    fn hold(
        words: &mut DeferredWords,
        text: &str,
        boundary_before: SentenceBoundary,
        vocabulary: &VocabularyMatcher,
    ) -> Undeferred {
        words.defer(
            text,
            Sources::default(),
            boundary_before,
            &CorrectionMode::ENGLISH_COMMANDS,
            vocabulary,
            |_| Preceding::Start,
        )
    }

    fn cut(text: &str, max_words: usize, vocabulary: &VocabularyMatcher) -> usize {
        let context = CutContext {
            before: Preceding::Start,
            max_words,
            mode: &CorrectionMode::ENGLISH_COMMANDS,
            edges: PhraseEdges::default(),
            waits_from: None,
        };
        vocabulary.spoken_deferred_from(text, context)
    }

    #[test]
    fn a_deferred_symbol_joins_the_word_typed_before_it() {
        let vocabulary = VocabularyMatcher::default();
        let mode = CorrectionMode::ENGLISH_COMMANDS;
        let mut words = DeferredWords::default();
        assert_eq!(
            words
                .defer(
                    "user underscore",
                    Sources::default(),
                    SentenceBoundary::Unknown,
                    &mode,
                    &vocabulary,
                    |_| Preceding::Start,
                )
                .text,
            "user"
        );
        let before = Preceding::Text("user");
        let next = words
            .defer(
                "id",
                Sources::default(),
                SentenceBoundary::Unknown,
                &mode,
                &vocabulary,
                |_| before,
            )
            .text;
        assert_eq!(next, "underscore id");
        let corrected = vocabulary
            .correct_spoken_after(&next, before, mode.writing, &mode.language)
            .unwrap();
        assert_eq!(corrected.text, "_id");
        // Type it with no space after "user".
        assert_eq!(corrected.attachment, Attachment::Joined);
        assert!(words.finish(&CorrectionMode::ENGLISH_COMMANDS).is_none());
    }

    #[test]
    fn a_whole_deferred_segment_keeps_its_reading() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(&mut words, "Hello.", SentenceBoundary::Unknown, &vocabulary).text,
            "Hello."
        );
        assert_eq!(
            hold(&mut words, "Twenty", SentenceBoundary::Ended, &vocabulary).text,
            ""
        );
        let undeferred = hold(
            &mut words,
            "one apples.",
            SentenceBoundary::GoesOn,
            &vocabulary,
        );
        assert_eq!(undeferred.text, "Twenty one apples.");
        assert_eq!(undeferred.boundary_before, SentenceBoundary::Ended);
    }

    #[test]
    fn words_deferred_after_a_sentence_end_read_it() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(
                &mut words,
                "It is. Twenty",
                SentenceBoundary::GoesOn,
                &vocabulary
            )
            .text,
            "It is."
        );
        let undeferred = hold(&mut words, "apples.", SentenceBoundary::GoesOn, &vocabulary);
        assert_eq!(undeferred.text, "Twenty apples.");
        assert_eq!(
            undeferred.boundary_before,
            SentenceBoundary::Marked(super::super::super::ClosingMark::Period)
        );
    }

    #[test]
    fn words_a_personal_rule_uses_are_released() {
        let vocabulary = listing(&["db2"]);
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(
                &mut words,
                "run d b two",
                SentenceBoundary::Unknown,
                &vocabulary
            )
            .text,
            "run d b two"
        );
        assert!(words.finish(&CorrectionMode::ENGLISH_COMMANDS).is_none());
    }

    #[test]
    fn words_a_term_keeps_as_heard_are_released() {
        let vocabulary = VocabularyMatcher::new(["Area Fifty One"]).unwrap();
        let mut words = DeferredWords::default();
        let heard = "visit area fifty one";
        assert_eq!(
            hold(&mut words, heard, SentenceBoundary::Unknown, &vocabulary).text,
            heard
        );
        assert!(words.finish(&CorrectionMode::ENGLISH_COMMANDS).is_none());
    }

    #[test]
    fn a_segment_with_no_words_keeps_the_deferred_mark() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(
                &mut words,
                "I have twenty.",
                SentenceBoundary::Unknown,
                &vocabulary
            )
            .text,
            "I have"
        );
        assert_eq!(
            hold(&mut words, "", SentenceBoundary::GoesOn, &vocabulary).text,
            ""
        );
        assert_eq!(
            words
                .finish(&CorrectionMode::ENGLISH_COMMANDS)
                .unwrap()
                .text,
            "twenty."
        );
    }

    #[test]
    fn only_fragments_that_can_reach_a_listed_word_wait() {
        let v = listing(&["PostgreSQL"]);
        for name in ["Pablo", "Priya", "PyTorch", "postgr2"] {
            assert_eq!(
                hold(
                    &mut DeferredWords::default(),
                    name,
                    SentenceBoundary::Unknown,
                    &v
                )
                .text,
                name
            );
        }
        // No ASCII word can supply a listed word's full-width digit.
        let wide = listing(&["Nvidia\u{ff12}"]);
        assert_eq!(
            hold(
                &mut DeferredWords::default(),
                "nvid",
                SentenceBoundary::Unknown,
                &wide
            )
            .text,
            "nvid"
        );
        for (start, end) in [("use postgre", "sql"), ("use pyst", "gresql")] {
            assert_eq!(
                streamed(&[(start, None), (end, None)], &v, Writing::Commands),
                "use PostgreSQL"
            );
        }
    }

    #[test]
    fn an_unfinished_quote_obeys_the_stream_hold_limit() {
        let vocabulary = listing(&["ID"]);
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(
                &mut words,
                "set x='server",
                SentenceBoundary::Unknown,
                &vocabulary
            )
            .text,
            "set"
        );
        let released = hold(
            &mut words,
            "one two three four five six seven eight nine",
            SentenceBoundary::Unknown,
            &vocabulary,
        );
        assert!(released.text.starts_with("x='server one two"));
    }

    #[rstest]
    #[case::trailing_symbol("user underscore", "user ")]
    #[case::symbol_after_punctuation("user, underscore", "user, underscore")]
    #[case::slash_after_an_english_word("run forward slash", "run ")]
    #[case::number_before_a_symbol("version two dot", "version ")]
    #[case::cents_may_follow("five dollars and", "")]
    #[case::number_word_in_prose("no one", "no ")]
    #[case::number_before_a_word("twenty one apples", "twenty one apples")]
    #[case::letters_that_begin_an_acronym("say T L D", "say ")]
    #[case::letters_that_spell_an_acronym("say T L D R", "say ")]
    #[case::a_lone_capital("so do I", "so do I")]
    fn each_step_says_which_words_it_defers(#[case] heard: &str, #[case] typed: &str) {
        let from = cut(
            crate::transcription::without_closing_mark(heard),
            MAX_DEFERRED_WORDS,
            &VocabularyMatcher::default(),
        );
        assert_eq!(&heard[..from.min(heard.len())], typed);
    }

    #[test]
    fn a_pause_releases_deferred_words_but_a_slash_waits_for_its_word() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        let typed = hold(
            &mut words,
            "open src forward slash",
            SentenceBoundary::Unknown,
            &vocabulary,
        );
        assert_eq!(typed.text, "open src");
        assert!(
            words
                .release_paused(&CorrectionMode::ENGLISH_COMMANDS, &vocabulary, &typed.text)
                .is_none()
        );
        let next = hold(&mut words, "main", SentenceBoundary::Unknown, &vocabulary);
        assert_eq!(next.text, "forward slash main");

        let mut words = DeferredWords::default();
        let typed = hold(
            &mut words,
            "version two dot",
            SentenceBoundary::Unknown,
            &vocabulary,
        );
        assert_eq!(typed.text, "version");
        let released = words
            .release_paused(&CorrectionMode::ENGLISH_COMMANDS, &vocabulary, &typed.text)
            .map(|undeferred| undeferred.text);
        assert_eq!(released.as_deref(), Some("two dot"));
        assert!(!words.is_deferring());
    }

    #[rstest]
    #[case::a_relative_path("cd dot dot forward slash", "src", "cd", "dot dot forward slash src")]
    #[case::a_number(
        "say two forward slash",
        "three apples",
        "say",
        "two forward slash three apples"
    )]
    #[case::a_provisional_mark(
        "cd dot dot forward slash.",
        "src",
        "cd",
        "dot dot forward slash src"
    )]
    #[case::a_provisional_mark_on_a_backslash(
        "open src back slash.",
        "main",
        "open src",
        "back slash main"
    )]
    fn a_pause_keeps_the_words_a_slash_may_still_change(
        #[case] said: &str,
        #[case] after_the_pause: &str,
        #[case] typed: &str,
        #[case] released: &str,
    ) {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        let first = hold(&mut words, said, SentenceBoundary::Unknown, &vocabulary);
        assert_eq!(first.text, typed);
        assert!(
            words
                .release_paused(&CorrectionMode::ENGLISH_COMMANDS, &vocabulary, &first.text)
                .is_none()
        );
        let next = hold(
            &mut words,
            after_the_pause,
            SentenceBoundary::GoesOn,
            &vocabulary,
        );
        assert_eq!(next.text, released);
    }

    #[test]
    fn a_name_start_past_the_word_bound_is_typed_and_a_shorter_one_deferred() {
        let vocabulary = VocabularyMatcher::new(["a-b-c-d-e-f", "b-c", "d-e-g"]).unwrap();
        let heard = "x a dash b dash c dash d dash e";
        let from = cut(heard, MAX_DEFERRED_WORDS, &vocabulary);
        assert_eq!(&heard[..from], "x a dash b dash c dash ");
    }

    #[rstest]
    #[case::first_word("open aria", "open ")]
    #[case::two_words("open app delegate", "open ")]
    #[case::up_to_a_symbol("open aria dash", "open ")]
    #[case::whole_name("open aria dash kit", "open aria dash kit")]
    #[case::through_a_pair("open arya", "open ")]
    #[case::no_name_starts("open area", "open area")]
    #[case::ends_on_a_multibyte_letter("open café", "open café")]
    fn a_segment_holds_the_start_of_a_spelled_name(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary = names();
        let from = cut(heard, MAX_DEFERRED_WORDS, &vocabulary);
        assert_eq!(&heard[..from], typed);
    }

    #[test]
    fn the_start_of_a_name_typed_as_heard_is_released() {
        let vocabulary = VocabularyMatcher::new(["New York City"]).unwrap();
        let mut words = DeferredWords::default();
        assert_eq!(
            hold(
                &mut words,
                "visit new york",
                SentenceBoundary::Unknown,
                &vocabulary
            )
            .text,
            "visit new york"
        );
        assert!(words.finish(&CorrectionMode::ENGLISH_COMMANDS).is_none());
    }

    #[test]
    fn a_long_number_is_typed_rather_than_deferred() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        let nine = "one two three four five six seven eight nine";
        assert_eq!(
            hold(&mut words, nine, SentenceBoundary::Unknown, &vocabulary).text,
            nine
        );
        assert!(words.finish(&CorrectionMode::ENGLISH_COMMANDS).is_none());
        let eight = "one two three four five six seven eight";
        assert_eq!(
            hold(&mut words, eight, SentenceBoundary::Unknown, &vocabulary).text,
            ""
        );
    }

    #[test]
    fn deferring_stops_once_a_hold_would_type_the_words() {
        let vocabulary = crowded();
        let forms = "cd tilde dot tilde dot tilde dot tilde dot tilde dot tilde";
        assert_eq!(cut(forms, usize::MAX, &vocabulary), "cd ".len());
        let from = cut(forms, 2, &vocabulary);
        assert!(from > "cd ".len() && forms[from..].split_whitespace().count() > 2);
    }
}
