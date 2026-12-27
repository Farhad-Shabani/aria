use std::ops::Range;

use crate::cancel::CancelToken;

use super::super::sentences::WordEnd;
use super::super::{Attachment, Language, SentenceBoundary};
use super::claim::{Claimed, Place};
use super::{
    Layer, RemoveHesitations, RemoveRepeats, TranscriptionError, VocabularyMatcher,
    check_cancelled, check_growth, growth_limit, numbers,
};
use super::{built_in_words, letters, symbols};

/// Joins the words around a spoken symbol, as in "user underscore id" →
/// `user_id`.
///
/// It never sees what came before, so "dot env" stays `dot env`.
/// [`VocabularyMatcher::correct_spoken`] types `.env` at a dictation's start.
#[derive(Debug, Clone, Copy, Default)]
pub struct JoinSymbols;

impl Layer for JoinSymbols {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        let max_bytes = growth_limit(text.len());
        let vocabulary = VocabularyMatcher::default();
        let (corrected, _) = vocabulary.correct_with(
            text,
            |claimed| {
                let reading = JoinContext {
                    vocabulary: &vocabulary,
                    writing: Writing::default(),
                    place: Place::MidDictation,
                    typed_len: 0,
                    after_symbol: false,
                    phrases: &[],
                };
                claim_each([Step::Symbols], text, reading, claimed);
            },
            &|bytes| {
                check_cancelled(cancel)?;
                check_growth(bytes, max_bytes)
            },
        )?;
        if let Some(corrected) = corrected {
            *text = corrected;
        }
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        Step::Symbols.understands(language)
    }
}

/// What dictated text is for. Only a named slash after a plain English
/// word types differently.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Writing {
    /// A terminal or editor. "run forward slash review" → `run /review`.
    #[default]
    Commands,
    /// A document or chat. "and forward slash or" → `and/or`.
    Prose,
}

pub(super) struct CorrectionMode {
    pub(super) writing: Writing,
    pub(super) language: Language,
    asked_to_drop_hesitations: bool,
    asked_to_drop_repeats: bool,
}

impl CorrectionMode {
    pub(super) const ENGLISH_COMMANDS: Self = Self {
        writing: Writing::Commands,
        language: Language::ENGLISH,
        asked_to_drop_hesitations: false,
        asked_to_drop_repeats: false,
    };

    pub(super) fn drop_hesitations(&mut self) {
        self.asked_to_drop_hesitations = true;
    }

    pub(super) fn drops_hesitations(&self) -> bool {
        self.asked_to_drop_hesitations && RemoveHesitations.understands(&self.language)
    }

    pub(super) fn drop_repeats(&mut self) {
        self.asked_to_drop_repeats = true;
    }

    pub(super) fn drops_repeats(&self) -> bool {
        self.asked_to_drop_repeats && RemoveRepeats.understands(&self.language)
    }
}

/// Dictated text as corrected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Corrected {
    pub text: String,
    /// Type `text` with this as
    /// [`Spacing::attachment`](crate::transcription::Spacing::attachment).
    pub attachment: Attachment,
}

/// A step that claims dictated words. Reading the words claims vocabulary
/// terms first, and typing applies personal rules last, to what no step
/// claimed. No step rewrites an earlier claim.
#[derive(Clone, Copy)]
pub(super) enum Step {
    /// The spoken forms of personal rules. The user's words come first, so
    /// "i eighteen n" types `i18n`, not `i 18 n`.
    Forms,
    /// Capitals said one by one that spell a listed acronym.
    Letters,
    /// Spoken numbers, written as digits.
    Numbers,
    WrittenNames,
    /// Built-in words, in the words the letters and numbers left: "sixty
    /// eight K" types `68 K`, not `60 8K`.
    BuiltInWords,
    /// Spoken symbols, which join their neighbors, claimed or not.
    Symbols,
}

/// What a join depends on besides the words. "and forward slash or" →
/// `and/or` in prose, `and /or` in commands.
#[derive(Clone, Copy)]
pub(super) struct JoinContext<'a> {
    pub(super) vocabulary: &'a VocabularyMatcher,
    pub(super) writing: Writing,
    pub(super) place: Place,
    /// How many bytes at the start of the text are a word typed earlier,
    /// which no join can retype.
    pub(super) typed_len: usize,
    after_symbol: bool,
    pub(super) phrases: &'a [Range<usize>],
}

/// The parts of a dictionary phrase, said whole, that a stream's cut left
/// in a text. A phrase cut on its left covers the text's start, and one
/// cut on its right covers its end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PhraseEdges {
    prefix_end: usize,
    suffix_start: Option<usize>,
}

impl PhraseEdges {
    pub(super) fn prefix(end: usize) -> Self {
        Self {
            prefix_end: end,
            suffix_start: None,
        }
    }

    pub(super) fn after_drop(self, at: usize) -> Self {
        Self::prefix(self.prefix_end.min(at))
    }

    fn spans(
        self,
        text: &str,
        typed_len: usize,
        vocabulary: &VocabularyMatcher,
    ) -> Vec<Range<usize>> {
        let mut spans = vocabulary.phrases_said(text);
        let offset = if typed_len == 0 { 0 } else { typed_len + 1 };
        if self.prefix_end > 0 {
            spans.push(offset..(offset + self.prefix_end).min(text.len()));
        }
        if let Some(start) = self.suffix_start {
            spans.push(offset + start..text.len());
        }
        spans
    }

    pub(super) fn split(
        self,
        text: &str,
        at: usize,
        vocabulary: &VocabularyMatcher,
    ) -> (Self, usize) {
        if at == 0 {
            return (Self::default(), self.prefix_end);
        }
        let mut left = Self::prefix(self.prefix_end.min(at));
        let mut right_end = self.prefix_end.saturating_sub(at);
        for span in self.spans(text, 0, vocabulary) {
            if span.start < at && at < span.end {
                left.suffix_start =
                    Some(left.suffix_start.map_or(span.start, |s| s.min(span.start)));
                right_end = right_end.max(span.end - at);
            }
        }
        (left, right_end)
    }
}

#[derive(Clone, Copy)]
pub(super) struct CutContext<'a> {
    /// What the text is typed after, so the cut reads a symbol that opens it
    /// as [`VocabularyMatcher::correct_spoken_after`] will.
    pub(super) before: Preceding<'a>,
    /// The cut stops moving once more words than this are deferred.
    pub(super) max_words: usize,
    pub(super) mode: &'a CorrectionMode,
    pub(super) edges: PhraseEdges,
    pub(super) waits_from: Option<usize>,
}

/// The steps of [`VocabularyMatcher::correct_spoken`], in order.
const SPOKEN: [Step; 6] = [
    Step::Forms,
    Step::Letters,
    Step::Numbers,
    Step::WrittenNames,
    Step::BuiltInWords,
    Step::Symbols,
];

// Only the steps before the first join claim when the deferred words are
// found, so a step that defers as it claims must come before it. Leaving
// out the steps a language doesn't understand keeps that order.
const _: () = {
    let mut index = 0;
    let mut joined = false;
    while index < SPOKEN.len() {
        assert!(
            !(joined && SPOKEN[index].defers_as_it_claims()),
            "a step that defers as it claims comes before the first join"
        );
        joined |= SPOKEN[index].joins();
        index += 1;
    }
};

fn steps(language: &Language) -> impl Iterator<Item = Step> + '_ {
    SPOKEN
        .into_iter()
        .filter(move |step| step.understands(language))
}

impl Step {
    /// Whether the step can read words heard in `language`. Numbers,
    /// built-in words and symbols are said in English words, which another
    /// language may use for something else, as Dutch "ten" means "at".
    fn understands(self, language: &Language) -> bool {
        match self {
            Self::Forms | Self::Letters => true,
            // English reads these names in the number pass so a spoken
            // symbol can still turn "P 2 forward slash four" into `P 2/4`.
            Self::WrittenNames => !language.is_english(),
            Self::Numbers | Self::BuiltInWords | Self::Symbols => language.is_english(),
        }
    }

    /// Defers more words, given where the cut now falls.
    fn defer(self, text: &str, reading: JoinContext<'_>, claimed: &mut Claimed<'_>) {
        match self {
            Self::Forms => reading
                .vocabulary
                .defer_waiting_forms(text, reading.typed_len, claimed),
            Self::Letters | Self::Numbers | Self::WrittenNames => {}
            Self::BuiltInWords => built_in_words::defer(text, reading.typed_len, claimed),
            Self::Symbols => symbols::defer(text, reading, claimed),
        }
    }

    /// Whether the step defers its words as it claims them, rather than in
    /// [`Self::defer`].
    const fn defers_as_it_claims(self) -> bool {
        match self {
            Self::Forms | Self::BuiltInWords | Self::Symbols => false,
            Self::Letters | Self::Numbers | Self::WrittenNames => true,
        }
    }

    /// Whether the step joins words into one claim, which more speech may
    /// still undo.
    const fn joins(self) -> bool {
        match self {
            Self::Forms
            | Self::Letters
            | Self::Numbers
            | Self::WrittenNames
            | Self::BuiltInWords => false,
            Self::Symbols => true,
        }
    }
}

#[derive(Default)]
struct Claims {
    apart: Vec<usize>,
    ends_on_symbol: bool,
    end: WordEnd,
}

fn claim_each<'a>(
    steps: impl IntoIterator<Item = Step>,
    text: &str,
    reading: JoinContext<'a>,
    claimed: &mut Claimed<'a>,
) -> Claims {
    let mut result = Claims::default();
    for step in steps {
        match step {
            Step::Forms => {
                reading.vocabulary.claim_forms(text, reading.place, claimed);
                // A later step can include the mark without making it part of the spelling.
                result.end = claimed.spelling_end(text);
            }
            Step::Letters => letters::claim(text, reading.vocabulary, claimed),
            Step::Numbers => {
                let unclaimed = !claimed.claims_end(text);
                let after_typed_symbol = reading.typed_len > 0 && reading.after_symbol;
                result.ends_on_symbol = numbers::claim(
                    text,
                    reading.vocabulary,
                    reading.phrases,
                    claimed,
                    after_typed_symbol,
                );
                if unclaimed && claimed.claims_end(text) {
                    result.end = WordEnd::Number;
                }
            }
            Step::WrittenNames => {
                numbers::claim_written_names(text, reading.vocabulary, reading.phrases, claimed);
            }
            Step::BuiltInWords => {
                built_in_words::claim(text, reading.phrases, claimed, |heard| {
                    symbols::numbers_joined(text, reading, heard)
                });
            }
            Step::Symbols => result.apart = symbols::claim(text, reading, claimed),
        }
    }
    result
}

/// What sits right before new dictated text. A spoken symbol at the
/// start of the new text joins only a word right before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Preceding<'a> {
    /// The dictation starts here. "dot env" → `.env`.
    Start,
    /// Text typed earlier. After `src`, "forward slash main" → `src/main`.
    /// A trailing space in the text stops the join. Empty text is
    /// [`Self::Start`].
    Text(&'a str),
    /// Text typed earlier whose last heard word names a symbol. An "oh"
    /// said next may start a number.
    AfterSymbol(&'a str),
    /// A finished sentence. "forward slash main" → ` /main`.
    SentenceEnd,
}

impl<'a> Preceding<'a> {
    fn typed_word(self) -> Option<&'a str> {
        match self {
            Self::Text(text) | Self::AfterSymbol(text) if !text.ends_with(char::is_whitespace) => {
                text.split_whitespace().next_back()
            }
            _ => None,
        }
    }

    fn join_context<'b>(
        self,
        vocabulary: &'b VocabularyMatcher,
        writing: Writing,
        typed_len: usize,
        phrases: &'b [Range<usize>],
    ) -> JoinContext<'b> {
        JoinContext {
            vocabulary,
            writing,
            place: match self {
                Self::Start | Self::Text("") | Self::AfterSymbol("") => Place::Start,
                _ => Place::MidDictation,
            },
            after_symbol: matches!(self, Self::AfterSymbol(_)),
            typed_len,
            phrases,
        }
    }
}

impl VocabularyMatcher {
    /// Corrects a dictation's whole `text`, heard in English, in one pass:
    /// terms, spoken forms, spelled acronyms, numbers, built-in words,
    /// symbols, then personal rules on what nothing claimed.
    pub fn correct_spoken(&self, text: &str, writing: Writing) -> Option<Corrected> {
        self.correct_spoken_in(text, writing, &Language::ENGLISH)
    }

    /// Like [`Self::correct_spoken`], for text heard in `language`. Every
    /// language joins names like `P 0` and `V 2.4` when the recognizer writes
    /// digits. Only English reads number words, built-in words and symbol names.
    pub fn correct_spoken_in(
        &self,
        text: &str,
        writing: Writing,
        language: &Language,
    ) -> Option<Corrected> {
        self.correct_spoken_after(text, Preceding::Start, writing, language)
    }

    /// Like [`Self::correct_spoken_in`], for text typed after `before`.
    pub(super) fn correct_spoken_after(
        &self,
        text: &str,
        before: Preceding<'_>,
        writing: Writing,
        language: &Language,
    ) -> Option<Corrected> {
        self.correct_spoken_after_with_phrases(
            text,
            before,
            writing,
            language,
            PhraseEdges::default(),
        )
        .0
    }

    pub(super) fn correct_spoken_after_with_phrases(
        &self,
        text: &str,
        before: Preceding<'_>,
        writing: Writing,
        language: &Language,
        edges: PhraseEdges,
    ) -> (Option<Corrected>, bool, SentenceBoundary) {
        let typed = before.typed_word();
        let lead = text.len() - text.trim_start().len();
        let attachment = |apart: &[usize], start: usize, corrected: &str| {
            let apart = apart.contains(&start)
                || symbols::period_opens_a_word(typed, corrected, text, self, || {
                    edges.prefix_end > lead
                        || edges.suffix_start == Some(lead)
                        || self.starts_with_phrase(text, false)
                });
            match apart {
                true => Attachment::Spaced,
                false => Attachment::Auto,
            }
        };
        let Some(typed) = typed else {
            let (result, claims, boundary) = self.spoken(text, 0, before, writing, language, edges);
            return (
                result.map(|text| Corrected {
                    attachment: attachment(&claims.apart, lead, &text),
                    text,
                }),
                claims.ends_on_symbol,
                boundary,
            );
        };
        // The typed word reads as the first word, so a symbol after it joins
        // it as it would any word. Whether a space still follows it says
        // whether one did.
        let read = format!("{typed} {text}");
        let (spoken, claims, boundary) =
            self.spoken(&read, typed.len(), before, writing, language, edges);
        let corrected = spoken.unwrap_or(read);
        let after = &corrected[typed.len()..];
        let (after, attachment) = match after.strip_prefix(' ') {
            Some(after) => (
                after,
                attachment(&claims.apart, typed.len() + 1 + lead, after),
            ),
            None => (after, Attachment::Joined),
        };
        let corrected = (attachment != Attachment::Auto || after != text).then(|| Corrected {
            text: after.to_owned(),
            attachment,
        });
        (corrected, claims.ends_on_symbol, boundary)
    }

    /// `text`, heard in `language`, corrected by every step that reads it,
    /// after its first `typed_len` bytes, a word already typed.
    ///
    /// Also returns the start of each claim that begins with a symbol
    /// joined only to the next word, as `--verbose`.
    fn spoken(
        &self,
        text: &str,
        typed_len: usize,
        before: Preceding<'_>,
        writing: Writing,
        language: &Language,
        edges: PhraseEdges,
    ) -> (Option<String>, Claims, SentenceBoundary) {
        let phrases = edges.spans(text, typed_len, self);
        let reading = before.join_context(self, writing, typed_len, &phrases);
        let mut claimed = self.claimed_spoken(text, typed_len);
        let result = claim_each(steps(language), text, reading, &mut claimed);
        let (corrected, boundary) = self.typed_spoken(text, typed_len, &claimed, result.end);
        (corrected, result, boundary)
    }

    /// Where the words at the end of dictated `text` that more speech may
    /// still change begin: the text's length when none may.
    /// [`DeferredWords`](super::deferred::DeferredWords) keeps them.
    ///
    /// Only the steps before the first join claim, because more speech may
    /// still undo a join. Next, the vocabulary defers a name the text ends
    /// partway through. Then every step defers more words until the cut
    /// stays put, or until more than `max_words` are deferred.
    pub(super) fn spoken_deferred_from(&self, text: &str, context: CutContext<'_>) -> usize {
        let Some(typed) = context.before.typed_word() else {
            return self.deferred_from(text, 0, context);
        };
        let read = format!("{typed} {text}");
        let offset = typed.len() + 1;
        let waits_from = context.waits_from.map(|at| offset + at);
        let context = CutContext {
            waits_from,
            ..context
        };
        self.deferred_from(&read, typed.len(), context)
            .saturating_sub(offset)
    }

    /// [`Self::spoken_deferred_from`] for `text` whose first
    /// `typed_len` bytes are a word already typed.
    fn deferred_from(&self, text: &str, typed_len: usize, context: CutContext<'_>) -> usize {
        let CutContext {
            before,
            max_words,
            mode,
            edges,
            waits_from,
        } = context;
        let unjoined = || steps(&mode.language).take_while(|step| !step.joins());
        let phrases = edges.spans(text, typed_len, self);
        let reading = before.join_context(self, mode.writing, typed_len, &phrases);
        let mut claimed = self.claimed_spoken(text, typed_len);
        claim_each(unjoined(), text, reading, &mut claimed);
        // Outside the loop: where a name or a repeat starts doesn't move with
        // the cut.
        super::vocabulary::defer_unclosed_assignment(text, typed_len, max_words, &mut claimed);
        self.defer_waiting_names(text, typed_len, max_words, &mut claimed);
        if let Some(waits_from) = waits_from {
            claimed.defer_claims_at(waits_from);
        }
        loop {
            let from = claimed.deferred_from();
            // The words before the cut type as their own text, so a step may
            // defer their end, as "two five oh" waits for more digits.
            let before = text[..from].trim_end();
            if typed_len < before.len() && before.len() < text.len() {
                let mut ended = self.claimed_spoken(before, typed_len);
                claim_each(unjoined(), before, reading, &mut ended);
                // Held words that open on a dot join a number typed before
                // them. So a number they leave as it is types now: `2026`
                // before "dot summary dot". A number word types now only
                // inside a name, as "two" in "service hyphen two". Alone it
                // is a count, which a dot reads only while it is heard.
                let settled = symbols::opens_on_a_dot(&text[from..])
                    && ended.words().last().is_some_and(|last| {
                        let heard = claimed.words();
                        let in_a_name = || {
                            let start = last.span.start;
                            last.joined.is_some()
                                && symbols::has_joined_prefix(text, reading, heard, start)
                        };
                        last.span.start == ended.deferred_from()
                            && heard.iter().any(|word| {
                                word.span == last.span
                                    && word.claim == last.claim
                                    && word.joined == last.joined
                            })
                            && (last.claim.is_some() || in_a_name())
                    });
                if ended.deferred_from() < before.len() && !settled {
                    claimed.defer_at(ended.deferred_from());
                }
            }
            for step in steps(&mode.language) {
                step.defer(text, reading, &mut claimed);
            }
            let to = claimed.deferred_from();
            if to == from || text[to..].split_whitespace().nth(max_words).is_some() {
                return to;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::super::Language;
    use super::super::corrector::tests::{listing, streamed};
    use super::super::vocabulary::PersonalRules;
    use super::super::{VocabularyMatcher, Writing};

    #[rstest]
    #[case::relative_path(
        VocabularyMatcher::default(),
        "open dot forward slash one dot service dot test dot",
        "js",
        "open ./one.service.test.js"
    )]
    #[case::xyz_domain(VocabularyMatcher::default(), "example", "dot xyz", "example.xyz")]
    #[case::xyz_domain_spelled(VocabularyMatcher::default(), "example dot x", "y z", "example.xyz")]
    #[case::absolute_path(
        VocabularyMatcher::default(),
        "open forward slash two dot g r a p h q",
        "l",
        "open /two.graphql"
    )]
    #[case::count_before_a_listed_stem(
        VocabularyMatcher::new(["test.js"]).unwrap(), "I have two dot test dot s q l i t", "e files",
        "I have two dot test.sqlite files"
    )]
    #[case::option_before_a_listed_stem(
        listing(&["help.md"]), "dot", "hyphen hyphen help", "dot --help"
    )]
    #[case::number_run_after_a_link(
        VocabularyMatcher::default(),
        "report hyphen one one",
        "two",
        "report-112"
    )]
    #[case::number_run_after_an_opener(
        VocabularyMatcher::default(),
        "hyphen one one",
        "one open",
        "-111 open"
    )]
    #[case::path_opener_before_number_words_that_stay_words(
        VocabularyMatcher::default(),
        "dot forward slash",
        "five five",
        "dot forward slash five five"
    )]
    fn a_stream_releases_only_settled_symbol_joins(
        #[case] vocabulary: VocabularyMatcher,
        #[case] first: &str,
        #[case] second: &str,
        #[case] expected: &str,
    ) {
        let heard = format!("{first} {second}");
        let whole = vocabulary.correct_spoken(&heard, Writing::Commands);
        assert_eq!(
            whole.as_ref().map_or(heard.as_str(), |text| &text.text),
            expected
        );
        assert_eq!(
            streamed(
                &[(first, None), (second, None)],
                &vocabulary,
                Writing::Commands
            ),
            expected
        );
    }

    fn corrected(heard: &str, terms: &[&str], learned: &[(&str, &str)]) -> String {
        let terms = terms.iter().map(|term| (*term).to_owned()).collect();
        let learned = learned
            .iter()
            .map(|(spoken, typed)| ((*spoken).to_owned(), (*typed).to_owned()))
            .collect();
        let vocabulary =
            VocabularyMatcher::compile(&[], PersonalRules::new(terms, learned)).unwrap();
        vocabulary
            .correct_spoken(heard, Writing::Commands)
            .map_or_else(|| heard.to_owned(), |corrected| corrected.text)
    }

    #[rstest]
    #[case::spoken_form_before_a_number("i eighteen n", &["i18n"], &[], "i18n")]
    #[case::learned_pair_before_a_number("open twenty four seven", &[], &[("twenty four seven", "24/7")], "open 24/7")]
    #[case::number_beside_a_spoken_form("i eighteen n twenty one", &["i18n"], &[], "i18n 21")]
    #[case::symbol_joins_a_spoken_form("i eighteen n underscore key", &["i18n"], &[], "i18n_key")]
    #[case::symbol_joins_a_number("version twenty dot twenty one", &[], &[], "version 20.21")]
    #[case::form_inside_punctuation("(teh, twenty one)", &[], &[("teh", "the")], "(the, 21)")]
    #[case::near_miss_beside_a_number("kubernets twenty one", &["Kubernetes"], &[], "Kubernetes 21")]
    #[case::form_with_a_symbol_inside("open cargo dot toml", &[], &[("cargo dot toml", "Cargo.toml")], "open Cargo.toml")]
    #[case::form_opening_on_a_symbol_joins("example dot com", &[], &[("dot com", ".com")], "example.com")]
    #[case::form_opening_on_a_name_said_apart("type back slash n here", &[], &[("back slash n", "newline")], "type \\n here")]
    #[case::form_naming_a_listed_run("it was hyphen hyphen frankly", &[], &[("hyphen hyphen", "—")], "it was — frankly")]
    #[case::form_naming_a_run_between_words("wait dot dot dot okay", &[], &[("dot dot dot", "…")], "wait … okay")]
    #[case::form_opening_on_a_symbol_with_no_word_before("dot com is taken", &[], &[("dot com", ".com")], ".com is taken")]
    #[case::listed_capital_after_a_number("at nine fifty five pm", &["PM"], &[], "at 9:55 PM")]
    #[case::listed_capital_inside_a_join("open aria dot toml", &["Aria"], &[], "open aria.toml")]
    #[case::listed_capital_on_a_pair_target("saying arya now", &["Aria"], &[("arya", "aria")], "saying Aria now")]
    #[case::learned_pair_before_an_acronym("say T L D R now", &[], &[("t l d r", "TL;DR")], "say TL;DR now")]
    fn each_step_keeps_what_an_earlier_one_claimed(
        #[case] heard: &str,
        #[case] terms: &[&str],
        #[case] learned: &[(&str, &str)],
        #[case] typed: &str,
    ) {
        assert_eq!(corrected(heard, terms, learned), typed);
    }

    #[rstest]
    #[case::number_words_in_dutch("ten slotte", "nl", "ten slotte")]
    #[case::symbol_names_in_german("user underscore id", "de", "user underscore id")]
    #[case::built_in_word_in_german("vier four K", "de", "vier four K")]
    #[case::spelled_acronym_in_german("sag T L D R", "de", "sag TLDR")]
    #[case::learned_pair_in_german("öffne arya", "de", "öffne aria")]
    #[case::number_words_in_regional_english("ten slotte", "en-GB", "10 slotte")]
    #[case::number_words_when_detected("ten slotte", "auto", "ten slotte")]
    #[case::written_priority("Fehler P 0", "de", "Fehler P0")]
    #[case::german_preposition("P 1 am Montag", "de", "P1 am Montag")]
    #[case::english_time("P 1 am Monday", "en", "P 1 am Monday")]
    #[case::english_measures(
        "P 1 million, Q 2 times, P 3 dollars",
        "auto",
        "P1 million, Q2 times, P3 dollars"
    )]
    #[case::written_units("P 1 GB, P 2%, Q 3 °C", "de", "P 1 GB, P 2%, Q 3 °C")]
    #[case::written_version("installeer (V 2.4)", "auto", "installeer (v2.4)")]
    #[case::unlisted_number("P 5 en Q 04", "nl", "P 5 en Q 04")]
    #[case::written_rating("V 8.5/10", "auto", "V 8.5/10")]
    #[case::only_digits(
        "P zero, V two point four, Q 1",
        "auto",
        "P zero, V two point four, Q1"
    )]
    #[case::spelled_acronym_when_detected("sag T L D R", "auto", "sag TLDR")]
    fn only_english_gets_the_english_steps(
        #[case] heard: &str,
        #[case] language: &str,
        #[case] typed: &str,
    ) {
        let learned = [("arya".to_owned(), "aria".to_owned())].into();
        let vocabulary =
            VocabularyMatcher::compile(&[], PersonalRules::new(Vec::new(), learned)).unwrap();
        let language: Language = language.parse().unwrap();
        let corrected = vocabulary.correct_spoken_in(heard, Writing::Commands, &language);
        assert_eq!(
            corrected
                .as_ref()
                .map_or(heard, |corrected| corrected.text.as_str()),
            typed
        );
    }

    #[test]
    fn a_term_keeps_its_number_words() {
        let vocabulary = VocabularyMatcher::new(["Area Fifty One"]).unwrap();
        assert_eq!(
            vocabulary.correct_spoken("area fifty one", Writing::Commands),
            None
        );
        assert_eq!(
            VocabularyMatcher::default()
                .correct_spoken("area fifty one", Writing::Commands)
                .map(|corrected| corrected.text)
                .as_deref(),
            Some("area 51")
        );
    }
}
