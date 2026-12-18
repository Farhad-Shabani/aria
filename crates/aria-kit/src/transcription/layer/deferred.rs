use super::super::Sources;
use super::super::sentences::{SentenceBoundary, goes_on, without_closing_mark};
use super::super::spacing::{Attachment, Caret, Ending, Spacing};
use super::correction::{PhraseEdges, Preceding};
use super::{VocabularyMatcher, Writing, letters, symbols};

/// More held words than this are typed rather than held, which bounds the
/// delay. A step reads no join across more words than this, so a stream
/// types what the whole text does.
pub(super) const MAX_HELD_WORDS: usize = 8;

/// Holds a segment's last words while the next segment may still change
/// them: a spoken symbol it may join, a number it may go on, a name it may
/// complete, a fragment it may merge into a listed word, a quoted
/// assignment its closing quote may complete, letters that may still spell
/// an acronym or a suffix, or the parts of a name that may still reach a
/// suffix.
///
/// Streaming can split "user underscore id", "twenty one" or "aria hyphen
/// kit" across segments. Correct what [`hold`](Self::hold) releases with
/// [`VocabularyMatcher::correct_spoken_after`], after the text already typed.
///
/// Who decides what:
///
/// - Each step of [`VocabularyMatcher::correct_spoken`] decides what it claims,
///   which of its words more speech may still change, and which spans a cut
///   must not split. A step defers its words as it claims them or in
///   `Step::defer`, and the hold follows it.
/// - The vocabulary defers the start of a name typed in its own spelling.
/// - `DeferredWords` holds the deferred words a segment ends on, at most
///   `MAX_HELD_WORDS`, and releases them ahead of the next segment.
/// - `sentences::goes_on` decides whether a closing mark drops, for a
///   segment's end and for held words alike.
/// - The caller decides when held words go out with nothing after them,
///   with [`finish`](Self::finish).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct DeferredWords {
    held: Option<Held>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    words: String,
    /// Bytes at the start belonging to a listed phrase that began in released text.
    phrase_prefix: usize,
    /// How the decode heard the word before the first held word.
    boundary_before: SentenceBoundary,
    sources: Sources,
}

/// Text a stream can type now, once [`DeferredWords`] has taken its share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Unheld {
    pub(super) text: String,
    pub(super) phrase_edges: PhraseEdges,
    /// How the decode heard the word before `text`. Words held from an
    /// earlier segment keep that segment's reading.
    pub(super) boundary_before: SentenceBoundary,
    /// The finalized words `text` was written from.
    pub(super) sources: Sources,
}

impl DeferredWords {
    /// Releases the held words and `text`, minus the words at its end that
    /// the next segment may still change. The steps of
    /// [`VocabularyMatcher::correct_spoken`] say which those are: each defers its
    /// own words. The held words keep their closing mark unless
    /// `boundary_before` says the sentence goes on.
    ///
    /// `before` gives what the released text is typed after, from whether
    /// a sentence ended before it. The steps read the text after it, as
    /// the correction will.
    #[must_use = "held words are owed to the transcript"]
    pub(super) fn hold<'t>(
        &mut self,
        text: &str,
        sources: Sources,
        boundary_before: SentenceBoundary,
        before: impl FnOnce(SentenceBoundary) -> Preceding<'t>,
        vocabulary: &VocabularyMatcher,
        writing: Writing,
    ) -> Unheld {
        // A segment with no words, as when it was all fillers, changes nothing held.
        if text.trim().is_empty() {
            return Unheld {
                text: String::new(),
                phrase_edges: PhraseEdges::default(),
                boundary_before,
                sources: Sources::default(),
            };
        }
        let mut unheld = self.release(text, sources, boundary_before, vocabulary);
        let unmarked = without_closing_mark(&unheld.text);
        let before = before(unheld.boundary_before);
        let from = vocabulary.spoken_deferred_from(
            unmarked,
            before,
            MAX_HELD_WORDS,
            writing,
            unheld.phrase_edges,
        );
        let (rest, held) = unheld.text.split_at(from);
        if from == unmarked.len() || held.split_whitespace().count() > MAX_HELD_WORDS {
            return unheld;
        }
        let rest = rest.trim_end();
        let (edges, phrase_prefix) = unheld.phrase_edges.split(&unheld.text, from, vocabulary);
        #[cfg(feature = "latency-bench")]
        let held_sources = {
            let typed_words = rest.split_whitespace().count();
            unheld
                .sources
                .split_off(typed_words, typed_words + held.split_whitespace().count())
        };
        #[cfg(not(feature = "latency-bench"))]
        let held_sources = Sources::default();
        self.held = Some(Held {
            words: held.to_owned(),
            phrase_prefix,
            boundary_before: match rest {
                "" => unheld.boundary_before,
                rest => SentenceBoundary::after(rest),
            },
            sources: held_sources,
        });
        unheld.text.truncate(rest.len());
        unheld.phrase_edges = edges;
        unheld
    }

    pub(super) fn is_holding(&self) -> bool {
        self.held.is_some()
    }

    /// The ordinals of the words held, while any are.
    #[cfg(feature = "latency-bench")]
    pub(super) fn held_sources(&self) -> Option<&[u32]> {
        self.held.as_ref().map(|held| held.sources.ordinals())
    }

    /// Releases the held words after a pause, unless they end on a named
    /// slash or backslash, letters, or a filename whose case still depends
    /// on whether the next word joins it.
    /// Those wait for the next word, as "dot dot forward slash" waits to
    /// type `../src` and "C I" waits to see if "think" follows.
    #[must_use = "held words are owed to the transcript"]
    pub(super) fn release_paused(
        &mut self,
        vocabulary: &VocabularyMatcher,
        typed: &str,
    ) -> Option<Unheld> {
        let waits = self.held.as_ref().is_some_and(|held| {
            let words = without_closing_mark(&held.words);
            symbols::ends_on_named_slash(words)
                || letters::ends_on_a_letter_word(words, vocabulary)
                || vocabulary.ends_on_filename_case_change(words, typed)
        });
        if waits {
            return None;
        }
        self.finish()
    }

    /// Releases the held words once nothing follows.
    #[must_use = "held words are owed to the transcript"]
    pub(super) fn finish(&mut self) -> Option<Unheld> {
        self.held.take().map(|held| Unheld {
            text: held.words,
            phrase_edges: PhraseEdges::prefix(held.phrase_prefix),
            boundary_before: held.boundary_before,
            sources: held.sources,
        })
    }

    /// The held words, then `text`. The result keeps the held words'
    /// sentence reading. The held words drop their closing mark when `text`
    /// goes on with their sentence.
    fn release(
        &mut self,
        text: &str,
        sources: Sources,
        boundary_before: SentenceBoundary,
        vocabulary: &VocabularyMatcher,
    ) -> Unheld {
        let Some(held) = self.held.take() else {
            return Unheld {
                text: text.to_owned(),
                phrase_edges: PhraseEdges::default(),
                boundary_before,
                sources,
            };
        };
        let words = if goes_on(boundary_before) {
            without_closing_mark(&held.words)
        } else {
            &held.words
        };
        let mut joined_sources = held.sources;
        joined_sources.join(&sources);
        Unheld {
            text: joined(words, text, vocabulary),
            phrase_edges: PhraseEdges::prefix(held.phrase_prefix.min(words.len())),
            boundary_before: held.boundary_before,
            sources: joined_sources,
        }
    }
}

fn joined(held: &str, text: &str, vocabulary: &VocabularyMatcher) -> String {
    let last_held = held.split_whitespace().next_back();
    let attachment = match symbols::period_opens_a_word(last_held, text, text, vocabulary, || {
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
    let mut joined = held.to_owned();
    joined.push_str(&Caret::between(held, "").insert_with(text, spacing));
    joined
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::super::Attachment;
    use super::super::corrector::tests::{crowded, listing, names, streamed};
    use super::*;

    /// Holds `text` with nothing typed before it, written as commands.
    fn hold(
        words: &mut DeferredWords,
        text: &str,
        boundary_before: SentenceBoundary,
        vocabulary: &VocabularyMatcher,
    ) -> Unheld {
        words.hold(
            text,
            Sources::default(),
            boundary_before,
            |_| Preceding::Start,
            vocabulary,
            Writing::Commands,
        )
    }

    #[test]
    fn a_held_symbol_joins_the_word_typed_before_it() {
        let vocabulary = VocabularyMatcher::default();
        let writing = Writing::Commands;
        let mut words = DeferredWords::default();
        assert_eq!(
            words
                .hold(
                    "user underscore",
                    Sources::default(),
                    SentenceBoundary::Unknown,
                    |_| Preceding::Start,
                    &vocabulary,
                    writing
                )
                .text,
            "user"
        );
        let before = Preceding::Text("user");
        let next = words
            .hold(
                "id",
                Sources::default(),
                SentenceBoundary::Unknown,
                |_| before,
                &vocabulary,
                writing,
            )
            .text;
        assert_eq!(next, "underscore id");
        let corrected = vocabulary
            .correct_spoken_after(&next, before, writing)
            .unwrap();
        assert_eq!(corrected.text, "_id");
        // Type it with no space after "user".
        assert_eq!(corrected.attachment, Attachment::Joined);
        assert!(words.finish().is_none());
    }

    #[test]
    fn a_whole_held_segment_keeps_its_reading() {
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
        let unheld = hold(
            &mut words,
            "one apples.",
            SentenceBoundary::GoesOn,
            &vocabulary,
        );
        assert_eq!(unheld.text, "Twenty one apples.");
        assert_eq!(unheld.boundary_before, SentenceBoundary::Ended);
    }

    #[test]
    fn words_held_after_a_sentence_end_read_it() {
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
        let unheld = hold(&mut words, "apples.", SentenceBoundary::GoesOn, &vocabulary);
        assert_eq!(unheld.text, "Twenty apples.");
        assert_eq!(
            unheld.boundary_before,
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
        assert!(words.finish().is_none());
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
        assert!(words.finish().is_none());
    }

    #[test]
    fn a_segment_with_no_words_keeps_the_held_mark() {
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
        assert_eq!(words.finish().unwrap().text, "twenty.");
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
        let from = VocabularyMatcher::default().spoken_deferred_from(
            without_closing_mark(heard),
            Preceding::Start,
            MAX_HELD_WORDS,
            Writing::Commands,
            PhraseEdges::default(),
        );
        assert_eq!(&heard[..from.min(heard.len())], typed);
    }

    #[test]
    fn a_pause_releases_held_words_but_a_slash_waits_for_its_word() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        let typed = hold(
            &mut words,
            "open src forward slash",
            SentenceBoundary::Unknown,
            &vocabulary,
        );
        assert_eq!(typed.text, "open src");
        assert!(words.release_paused(&vocabulary, &typed.text).is_none());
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
            .release_paused(&vocabulary, &typed.text)
            .map(|unheld| unheld.text);
        assert_eq!(released.as_deref(), Some("two dot"));
        assert!(!words.is_holding());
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
        assert!(words.release_paused(&vocabulary, &first.text).is_none());
        let next = hold(
            &mut words,
            after_the_pause,
            SentenceBoundary::GoesOn,
            &vocabulary,
        );
        assert_eq!(next.text, released);
    }

    #[test]
    fn a_name_start_past_the_word_bound_is_typed_and_a_shorter_one_held() {
        let vocabulary = VocabularyMatcher::new(["a-b-c-d-e-f", "b-c", "d-e-g"]).unwrap();
        let heard = "x a dash b dash c dash d dash e";
        let from = vocabulary.spoken_deferred_from(
            heard,
            Preceding::Start,
            MAX_HELD_WORDS,
            Writing::Commands,
            PhraseEdges::default(),
        );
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
        let from = vocabulary.spoken_deferred_from(
            heard,
            Preceding::Start,
            MAX_HELD_WORDS,
            Writing::Commands,
            PhraseEdges::default(),
        );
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
        assert!(words.finish().is_none());
    }

    #[test]
    fn a_long_number_is_typed_rather_than_held() {
        let vocabulary = VocabularyMatcher::default();
        let mut words = DeferredWords::default();
        let nine = "one two three four five six seven eight nine";
        assert_eq!(
            hold(&mut words, nine, SentenceBoundary::Unknown, &vocabulary).text,
            nine
        );
        assert!(words.finish().is_none());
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
        assert_eq!(
            vocabulary.spoken_deferred_from(
                forms,
                Preceding::Start,
                usize::MAX,
                Writing::Commands,
                PhraseEdges::default()
            ),
            "cd ".len()
        );
        let from = vocabulary.spoken_deferred_from(
            forms,
            Preceding::Start,
            2,
            Writing::Commands,
            PhraseEdges::default(),
        );
        assert!(from > "cd ".len() && forms[from..].split_whitespace().count() > 2);
    }
}
