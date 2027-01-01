use std::borrow::Cow;
use std::collections::HashSet;
use std::convert::Infallible;
use std::ops::Range;

use crate::cancel::CancelToken;
use crate::transcription::sentences::WordEnd;
use crate::transcription::{ClosingMark, FavoredWords, SentenceBoundary, without_closing_mark};

pub(super) mod built_in;
mod fuzzy;
mod personal;
mod table;
mod variants;
pub(super) use fuzzy::is_english;
pub use fuzzy::is_english_or_plural;
pub use personal::PersonalRules;
use table::{Bucket, Settled};
pub use table::{Holders, NameTable, SLOTS, Slot, TableWatch};

use super::claim::{Claimed, Place, Spelling, Word};
use super::symbol_words;

const MAX_TERMS: usize = 100_000;
/// The most one compiled [`VocabularyMatcher`] may hold, as its
/// [`VocabularyMatcher::estimated_bytes`] counts, whatever build budget it is given.
const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;
const MAX_NAME_BYTES: usize = 256;
/// The slot a one-source table holds its names in.
const ONLY: Slot = Slot::FIRST;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    pub canonical: String,
    pub priority: u32,
}

#[derive(Debug, thiserror::Error)]
pub enum MatchError {
    #[error("vocabulary compilation was cancelled")]
    Cancelled,
    #[error("vocabulary exceeds the snapshot limit")]
    TooLarge,
    #[error("vocabulary contains an invalid name")]
    InvalidName,
}

// Weakest first: a form goes to the stronger origin whatever the priority.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Origin {
    Respelled,
    Spoken,
    Written,
}

/// The names one table holds for one served set of its sources.
#[derive(Clone, Default)]
pub struct VocabularyMatcher {
    table: NameTable,
    served: Holders,
    term_count: usize,
}

impl Claimed<'_> {
    pub(super) fn claims_end(&self, text: &str) -> bool {
        self.words()
            .last()
            .is_some_and(|word| word.span.end == text.len() && word.claim.is_some())
    }

    pub(super) fn spelling_end(&self, text: &str) -> WordEnd {
        if self
            .words()
            .last()
            .is_some_and(|word| word.span.end == text.len() && word.spelling.is_some())
        {
            WordEnd::Spelling
        } else {
            WordEnd::Decoded
        }
    }
}

impl NameTable {
    /// The names `served` holds, as one matcher.
    pub fn matcher(&self, served: Holders) -> VocabularyMatcher {
        let served = served.intersection(self.live());
        VocabularyMatcher {
            term_count: self.term_count(served),
            table: self.clone(),
            served,
        }
    }
}

impl VocabularyMatcher {
    pub fn new(terms: impl IntoIterator<Item = impl AsRef<str>>) -> Result<Self, MatchError> {
        let mut ranked = Vec::new();
        for term in terms {
            if ranked.len() == MAX_TERMS {
                return Err(MatchError::TooLarge);
            }
            let canonical = term.as_ref();
            validate_name(canonical)?;
            ranked.push(Term {
                canonical: canonical.to_owned(),
                priority: 1,
            });
        }
        Self::compile(&ranked, PersonalRules::default())
    }

    pub fn compile(terms: &[Term], personal: PersonalRules) -> Result<Self, MatchError> {
        Self::compile_with(terms, personal, &CancelToken::never())
    }

    pub fn compile_with(
        terms: &[Term],
        personal: PersonalRules,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        Self::compile_within(terms, personal, usize::MAX, cancel)
    }

    /// The matcher and temporary respelling index share `build_budget` bytes.
    /// The finished matcher also has its own snapshot size limit.
    pub fn compile_within(
        terms: &[Term],
        personal: PersonalRules,
        build_budget: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        Self::compile_paths_within(terms, &[], personal, build_budget, cancel)
    }

    /// As [`Self::compile_within`], with a project's path names, which
    /// count toward the snapshot size limit as terms do.
    pub fn compile_paths_within(
        terms: &[Term],
        path_names: &[&str],
        personal: PersonalRules,
        build_budget: usize,
        cancel: &CancelToken,
    ) -> Result<Self, MatchError> {
        if cancel.is_cancelled() {
            return Err(MatchError::Cancelled);
        }
        if terms.len() > MAX_TERMS {
            return Err(MatchError::TooLarge);
        }
        let limit = build_budget.min(MAX_SNAPSHOT_BYTES);
        let table = NameTable::compile(terms, path_names, personal, limit, cancel)?;
        Ok(Self {
            term_count: terms.len(),
            ..table.matcher(Holders::of(ONLY))
        })
    }

    /// Adds the project's path names: "crates forward slash aria" →
    /// `crates/aria`. They count toward `limit` and the snapshot size, as
    /// terms do.
    pub fn with_path_names(
        self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
        limit: usize,
    ) -> Result<Self, MatchError> {
        let limit = limit.min(MAX_SNAPSHOT_BYTES);
        let (terms, paths) = self.table.terms_of(self.served);
        let mut paths: HashSet<String> = paths.into_iter().collect();
        // Each new name costs at least its text, so reading stops once
        // those alone pass `limit`.
        let mut added = 0;
        for name in names {
            let name = name.as_ref().to_lowercase();
            let bytes = size_of::<String>() + name.len();
            if paths.insert(name) {
                added += bytes;
                if added > limit {
                    return Err(MatchError::TooLarge);
                }
            }
        }
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        // A one-source table grows in place. A view of a shared one starts
        // a table of its own, so other sources' names stay out.
        let grows = self.served == Holders::of(ONLY)
            && Slot::all().all(|slot| slot == ONLY || !self.table.holds(slot));
        let base = if grows {
            self.table
        } else {
            NameTable::new(self.table.personal().clone())
        };
        let term_count = self.term_count;
        let table = base.with_part(ONLY, &terms, &paths, limit, &CancelToken::never())?;
        if table.estimated_bytes() > limit {
            return Err(MatchError::TooLarge);
        }
        Ok(Self {
            term_count,
            ..table.matcher(Holders::of(ONLY))
        })
    }

    pub(super) fn names_a_path(&self, word: &str) -> bool {
        self.table.names_a_path(word, self.served)
    }

    pub fn term_count(&self) -> usize {
        self.term_count
    }
    pub fn estimated_bytes(&self) -> usize {
        self.table.estimated_bytes()
    }

    fn personal(&self) -> &PersonalRules {
        self.table.personal()
    }

    /// Returns only personal words, excluding project names.
    pub fn favored(&self) -> FavoredWords {
        self.personal().favored()
    }

    pub fn correct(&self, text: &str) -> Option<String> {
        self.correct_segment(text).0
    }

    pub fn correct_segment(&self, text: &str) -> (Option<String>, SentenceBoundary) {
        self.correct_segment_checked(text, &no_check)
            .unwrap_or_else(|never| match never {})
    }

    pub(super) fn correct_checked<E>(
        &self,
        text: &str,
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<Option<String>, E> {
        Ok(self.correct_segment_checked(text, check)?.0)
    }

    fn correct_segment_checked<E>(
        &self,
        text: &str,
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<(Option<String>, SentenceBoundary), E> {
        if self.term_count == 0 {
            check(text.len())?;
            if QuotedValues::opener(text).is_none() {
                let (corrected, _, end) =
                    self.personal()
                        .apply_checked(text, 0..text.len(), 0, check)?;
                let boundary = SentenceBoundary::after_correction(text, &corrected, end);
                return Ok(((corrected != text).then_some(corrected), boundary));
            }
        }
        self.correct_with(text, |_| {}, check)
    }

    /// `text` corrected by `claim`, between reading its words, which claims
    /// vocabulary terms, and typing them, which applies personal rules to
    /// what nothing claimed.
    pub(super) fn correct_with<'a, E>(
        &'a self,
        text: &'a str,
        claim: impl FnOnce(&mut Claimed<'a>),
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<(Option<String>, SentenceBoundary), E> {
        let claimed = self.claimed(text, claim, check)?;
        self.typed(text, claimed.words(), 0, claimed.spelling_end(text), check)
    }

    pub(super) fn claimed<'a, E>(
        &'a self,
        text: &'a str,
        claim: impl FnOnce(&mut Claimed<'a>),
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<Claimed<'a>, E> {
        check(text.len())?;
        let mut claimed = Claimed::new(self.words(text, check)?, text.len());
        claim(&mut claimed);
        Ok(claimed)
    }

    pub(super) fn typed_spoken(
        &self,
        text: &str,
        typed_len: usize,
        claimed: &Claimed<'_>,
        end: WordEnd,
    ) -> (Option<String>, SentenceBoundary) {
        self.typed(text, claimed.words(), typed_len, end, &no_check)
            .unwrap_or_else(|never| match never {})
    }

    /// Like [`Self::claimed`], for dictated text, which nothing cancels.
    /// Its first `typed_len` bytes are a word already typed. That word types
    /// as it stands: no term reads across it, and no step changes it.
    pub(super) fn claimed_spoken<'a>(&'a self, text: &'a str, typed_len: usize) -> Claimed<'a> {
        let mut words = Vec::new();
        if typed_len > 0 {
            words.push(Word::claimed(
                0..typed_len,
                Cow::Borrowed(&text[..typed_len]),
            ));
        }
        let heard = self
            .words(&text[typed_len..], &no_check)
            .unwrap_or_else(|never| match never {});
        words.extend(heard.into_iter().map(|word| Word {
            span: word.span.start + typed_len..word.span.end + typed_len,
            ..word
        }));
        Claimed::new(words, text.len())
    }

    pub(super) fn claim_forms<'a>(&'a self, text: &str, place: Place, claimed: &mut Claimed<'a>) {
        self.personal().claim(text, place, claimed);
    }

    pub(super) fn without_sentence_mark<'t>(&self, text: &'t str) -> &'t str {
        let bare = without_closing_mark(text);
        if bare.len() == text.len() {
            return text;
        }
        let mut unclaimed = 0;
        let mut spelling = None;
        if self.term_count != 0 || QuotedValues::opener(text).is_some() {
            self.scan_words(text, &no_check, |word| {
                if word.claim.is_some() {
                    unclaimed = word.span.end;
                    spelling = word.spelling;
                }
            })
            .unwrap_or_else(|never| match never {});
        }
        let literal = if unclaimed == text.len() {
            spelling == Some(Spelling::Whole)
        } else {
            self.personal().claims_last_mark(&text[unclaimed..])
        };
        if literal { text } else { bare }
    }

    /// The first `typed_len` bytes of `text` are a word already typed.
    pub(super) fn defer_waiting_forms(
        &self,
        text: &str,
        typed_len: usize,
        claimed: &mut Claimed<'_>,
    ) {
        self.personal()
            .defer_waiting_forms(text, typed_len, claimed);
    }

    /// Whether `said`, the words a text ends on, stop partway through a
    /// spoken form or a name, as "R and" does in "R and D".
    pub(super) fn ends_inside_a_term(&self, said: &str) -> bool {
        self.personal().ends_inside_a_form(said) || self.begins_a_name(said)
    }

    /// Whether `said` begins a longer spelling of a name, as "aria" does
    /// "aria hyphen kit". A bracket or quote may open it: "(aria".
    fn begins_a_name(&self, said: &str) -> bool {
        let said = said.trim_start_matches(OPENING_MARKS);
        let indexed = first_word(said)
            .and_then(|first| self.table.bucket(first.as_ref()))
            .is_some_and(|bucket| {
                self.table
                    .begins_a_spelled_form(bucket, &normalize(said), self.served)
            });
        indexed || self.begins_a_dictionary_name(said)
    }

    /// Whether `said` begins a dictionary word that holds a symbol, up to
    /// one of its symbols: "cargo" and "cargo dot" begin `Cargo.toml`. Its
    /// joined words type its spelling through [`Self::spelling_of_name`].
    fn begins_a_dictionary_name(&self, said: &str) -> bool {
        let written = joined(said);
        let ends_on_a_symbol = written.ends_with(symbol_words::is_symbol);
        self.personal()
            .chars_after(&written)
            .any(|next| ends_on_a_symbol || symbol_words::is_symbol(next))
    }

    /// The spelling the project or the dictionary lists a name in, whatever
    /// case `written` is in: `Cargo.toml` for "cargo.toml".
    pub(super) fn spelling_of_name(&self, written: &str) -> Option<&str> {
        let form = normalize(written);
        let indexed = first_word(&form)
            .and_then(|first| self.table.bucket(first.as_ref()))
            .and_then(|bucket| self.table.settle(bucket, &form, self.served))
            .and_then(|settled| settled.typed());
        indexed.or_else(|| self.personal().listed_spelling(written))
    }

    /// Whether `written`, in any case, begins a longer listed name:
    /// `press.r` begins `press.rs`.
    pub(super) fn begins_a_written_name(&self, written: &str) -> bool {
        let form = normalize(written);
        let indexed = first_word(&form)
            .and_then(|first| self.table.bucket(first.as_ref()))
            .is_some_and(|bucket| self.table.begins_a_written_form(bucket, &form, self.served));
        indexed || self.personal().chars_after(&form).next().is_some()
    }

    pub(super) fn listed_spelling(&self, letters: &str) -> Option<&str> {
        self.personal().listed_spelling(letters)
    }

    pub(super) fn ends_on_filename_case_change(&self, text: &str, typed: &str) -> bool {
        let text = text.trim_end();
        let Some(word) = text
            .split_whitespace()
            .next_back()
            .filter(|w| w.contains('.'))
        else {
            return false;
        };
        let start = text.len() - word.len();
        if self.term_count > 0 {
            let words = self
                .words(text, &no_check)
                .unwrap_or_else(|never| match never {});
            if words
                .iter()
                .any(|w| w.claim.is_some() && w.span.end > start)
            {
                return false;
            }
        }
        let before = if start == 0 { typed } else { "" };
        self.personal().changes_filename_case(word, before)
    }

    /// Whether the dictionary lists `words` as written, in any case, as
    /// "T L D R" or "t l d r".
    pub(super) fn lists_as_written(&self, words: &str) -> bool {
        self.personal().lists_as_written(words)
    }

    /// The bytes of `text` that say a whole dictionary phrase whose words
    /// stay as said.
    pub(super) fn phrases_said(&self, text: &str) -> Vec<Range<usize>> {
        self.personal().phrases_said(text)
    }

    pub(super) fn starts_with_phrase(&self, text: &str, allow_unfinished: bool) -> bool {
        self.personal().starts_with_phrase(text, allow_unfinished)
    }

    pub(super) fn acronyms(&self) -> impl Iterator<Item = &str> {
        self.personal().acronyms()
    }

    // A name matches only within one text, so a text ending on a name's start
    // holds it: "open aria" may go on as "hyphen kit".
    pub(super) fn defer_waiting_names(
        &self,
        text: &str,
        typed_len: usize,
        max_words: usize,
        claimed: &mut Claimed<'_>,
    ) {
        let begins_a_name = |start: usize| {
            !continues_word(text[..start].chars().rev()) && self.begins_a_name(&text[start..])
        };
        let words = claimed.words();
        // A claimed span can hold several words, so count words, not spans.
        let earliest = words[words.len().saturating_sub(max_words)..]
            .iter()
            .map(|word| word.span.start)
            .filter(|&start| start >= typed_len)
            .filter(|&start| text[start..].split_whitespace().nth(max_words).is_none())
            .find(|&start| begins_a_name(start));
        if let Some(start) = earliest {
            claimed.defer_at(start);
        }
    }

    /// `text` with each claim typed, and personal rules applied to the
    /// spans nothing claimed.
    fn typed<E>(
        &self,
        text: &str,
        words: &[Word<'_>],
        typed_len: usize,
        end: WordEnd,
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<(Option<String>, SentenceBoundary), E> {
        let mut output = String::with_capacity(text.len());
        let mut unclaimed = 0;
        for word in words {
            let Some(typed) = &word.claim else {
                continue;
            };
            let (personal, _, _) = self.personal().apply_checked(
                text,
                unclaimed..word.span.start,
                typed_len,
                &|bytes| check(output.len().saturating_add(bytes)),
            )?;
            output.push_str(&personal);
            check(output.len().saturating_add(typed.len()))?;
            output.push_str(typed);
            unclaimed = word.span.end;
        }
        let (personal, _, personal_end) =
            self.personal()
                .apply_checked(text, unclaimed..text.len(), typed_len, &|bytes| {
                    check(output.len().saturating_add(bytes))
                })?;
        output.push_str(&personal);
        let end = if unclaimed == text.len() {
            end
        } else {
            personal_end
        };
        let boundary = SentenceBoundary::after_correction(text, &output, end);
        Ok(((output != text).then_some(output), boundary))
    }

    fn words<'a, E>(
        &'a self,
        text: &'a str,
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<Vec<Word<'a>>, E> {
        let mut words = Vec::new();
        self.scan_words(text, check, |word| words.push(word))?;
        Ok(words)
    }

    fn scan_words<'a, E>(
        &'a self,
        text: &'a str,
        check: &impl Fn(usize) -> Result<(), E>,
        mut emit: impl FnMut(Word<'a>),
    ) -> Result<(), E> {
        let plain = Word::plain;
        let mut word_start = None;
        let mut position = 0;
        let mut values = QuotedValues::new(text).map(|value| value.span).peekable();
        while position < text.len() {
            check(0)?;
            if let Some(value) = values.next_if(|value| value.start == position) {
                if let Some(start) = word_start.take() {
                    emit(plain(start..position));
                }
                position = value.end;
                emit(Word::claimed(value.clone(), Cow::Borrowed(&text[value])));
                continue;
            }
            let unquoted = &text[..values.peek().map_or(text.len(), |value| value.start)];
            let rest = &unquoted[position..];
            let character = rest.chars().next().unwrap();
            if character.is_whitespace() {
                if let Some(start) = word_start.take() {
                    emit(plain(start..position));
                }
                position += character.len_utf8();
                continue;
            }
            let matched = if !continues_word(text[..position].chars().rev()) {
                match first_word(rest).and_then(|first| self.table.bucket(first.as_ref())) {
                    Some(bucket) => self.find(unquoted, position, bucket, check)?,
                    None => None,
                }
            } else {
                None
            };
            let Some((end, settled)) = matched else {
                word_start.get_or_insert(position);
                position += character.len_utf8();
                continue;
            };
            if let Some(start) = word_start.take() {
                emit(plain(start..position));
            }
            let term = settled.typed().unwrap_or(&text[position..end]);
            let shared = !text[position..end].ends_with(ClosingMark::is_mark)
                && ClosingMark::shared_by(term, text[end..].chars());
            let end = match text[end..].chars().next() {
                Some(mark) if shared => end + mark.len_utf8(),
                _ => end,
            };
            emit(Word::spelled(position..end, term, shared));
            position = end;
        }
        if let Some(start) = word_start {
            emit(plain(start..text.len()));
        }
        Ok(())
    }

    fn find<'a, E>(
        &'a self,
        text: &str,
        start: usize,
        bucket: &'a Bucket,
        check: &impl Fn(usize) -> Result<(), E>,
    ) -> Result<Option<(usize, Settled<'a>)>, E> {
        let mut normalized = String::new();
        let mut count = 0;
        let mut whitespace = false;
        let mut longest = None;
        for (offset, character) in text[start..].char_indices() {
            check(0)?;
            if character.is_whitespace() {
                if whitespace {
                    continue;
                }
                normalized.push(' ');
                count += 1;
            } else {
                for folded in character.to_lowercase() {
                    normalized.push(folded);
                    count += 1;
                }
            }
            whitespace = character.is_whitespace();
            if count > bucket.max_chars() {
                break;
            }
            let end = start + offset + character.len_utf8();
            if !continues_word(text[end..].chars())
                && let Some(settled) = self.table.settle(bucket, &normalized, self.served)
            {
                longest = Some((end, settled));
            }
        }
        Ok(longest)
    }
}

struct QuotedValue {
    span: std::ops::Range<usize>,
    closed: bool,
}

struct QuotedValues<'a> {
    text: &'a str,
    position: usize,
}

impl<'a> QuotedValues<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, position: 0 }
    }

    fn opener(text: &str) -> Option<(usize, char)> {
        text.match_indices('=').find_map(|(equal, _)| {
            let start = equal + 1;
            let quote = text[start..].chars().next()?;
            matches!(quote, '\'' | '"').then_some((start, quote))
        })
    }
}

impl Iterator for QuotedValues<'_> {
    type Item = QuotedValue;

    fn next(&mut self) -> Option<Self::Item> {
        let rest = &self.text[self.position..];
        let (start, quote) = Self::opener(rest)?;
        let content = &rest[start + 1..];
        let mut escaped = false;
        let close = content.char_indices().find(|&(_, c)| {
            let closes = !escaped && c == quote;
            escaped = !escaped && c == '\\' && quote == '"';
            closes
        });
        // An unmatched opening quote protects its first token. The stream
        // can still wait for a closing quote before it publishes that token.
        let length = match close {
            Some((end, _)) => end + 1,
            None => content.find(char::is_whitespace).unwrap_or(content.len()),
        };
        let start = self.position + start;
        self.position = start + 1 + length;
        Some(QuotedValue {
            span: start..self.position,
            closed: close.is_some(),
        })
    }
}

pub(super) fn defer_unclosed_assignment(
    text: &str,
    typed_len: usize,
    max_words: usize,
    claimed: &mut Claimed<'_>,
) {
    for value in QuotedValues::new(text).filter(|value| !value.closed) {
        // Keep the assignment name with its value across the segment join.
        let start = text[..value.span.start]
            .trim_end_matches(|c: char| !c.is_whitespace())
            .len();
        if start >= typed_len && text[start..].split_whitespace().nth(max_words).is_none() {
            claimed.defer_at(start);
            break;
        }
    }
}

fn validate_name(name: &str) -> Result<(), MatchError> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || name.chars().any(char::is_control)
        || name.trim() != name
    {
        return Err(MatchError::InvalidName);
    }
    Ok(())
}

/// The marks that open a bracket or a quote before a word.
pub(super) const OPENING_MARKS: [char; 6] = ['(', '[', '{', '"', '\'', '’'];

// A symbol with no word beyond it, as a sentence's final dot, ends the word.
fn continues_word(mut outward: impl Iterator<Item = char>) -> bool {
    match outward.next() {
        Some(character) if is_word(character) => true,
        Some(character) if symbol_words::is_symbol(character) => {
            outward.next().is_some_and(is_word)
        }
        _ => false,
    }
}

/// Whether `character` can sit inside a word, a combining accent included.
fn is_word(character: char) -> bool {
    character.is_alphanumeric() || unicode_ident::is_xid_continue(character)
}

fn first_word(text: &str) -> Option<Cow<'_, str>> {
    let first = text.chars().next()?;
    if first.is_whitespace() {
        return None;
    }
    if !is_word(first) {
        return Some(Cow::Borrowed(&text[..first.len_utf8()]));
    }
    let word = &text[..text.find(|c| !is_word(c)).unwrap_or(text.len())];
    // Most words are lowercase already, so skip the allocation.
    if word.chars().all(|c| c.to_lowercase().eq([c])) {
        return Some(Cow::Borrowed(word));
    }
    Some(Cow::Owned(
        word.chars()
            .flat_map(char::to_lowercase)
            .take_while(|c| is_word(*c))
            .collect(),
    ))
}

pub fn matching_forms(canonical: &str) -> impl Iterator<Item = String> {
    std::iter::once(normalize(canonical)).chain(aliases(canonical))
}

/// What `said` types with each symbol's name as its symbol and no spaces,
/// in small letters: "cargo dot" → `cargo.`.
fn joined(said: &str) -> String {
    let words: Vec<&str> = said.split_whitespace().collect();
    let mut joined = String::new();
    let mut index = 0;
    while index < words.len() {
        match symbol_words::leading_name(words[index..].iter().copied()) {
            Some(name) if name.sentence_mark.is_none() => {
                joined.push_str(name.typed);
                index += name.word_count;
            }
            _ => {
                joined.push_str(&words[index].to_lowercase());
                index += 1;
            }
        }
    }
    joined
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn spoken_symbol(character: char, hyphen: &'static str, name: usize) -> Option<&'static str> {
    match character {
        '-' => Some(hyphen),
        _ => {
            let names = symbol_words::listed_names(character);
            names.get(name).or(names.first()).copied()
        }
    }
}

fn no_check(_: usize) -> Result<(), Infallible> {
    Ok(())
}

#[derive(Clone, Copy)]
enum Said {
    Whole,
    Words,
    Letters,
}

fn expand_symbols(text: &str, hyphen: &'static str, name: usize, said: Said) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut part = String::new();
    for character in text.chars() {
        let Some(symbol) = spoken_symbol(character, hyphen, name) else {
            part.push(character);
            continue;
        };
        push_part(&part, said, &mut words);
        part.clear();
        words.push(symbol.to_owned());
    }
    push_part(&part, said, &mut words);
    words
}

fn push_unique_alias(aliases: &mut Vec<String>, canonical_lower: &str, raw: &str) {
    let alias = normalize(raw);
    if alias != canonical_lower && !aliases.contains(&alias) {
        aliases.push(alias);
    }
}

fn aliases(canonical: &str) -> Vec<String> {
    let canonical_lower = canonical.to_lowercase();
    if !has_symbol(canonical) {
        if spells_without_symbol(canonical) {
            let words = spoken_words(canonical);
            if words.len() >= 2 {
                let alias = normalize(&words.join(" "));
                if alias != canonical_lower {
                    return vec![alias];
                }
            }
        }
        return Vec::new();
    }
    let mut aliases = Vec::new();
    let hyphens: Vec<&'static str> = [symbol_words::DASH]
        .into_iter()
        .chain(symbol_words::word('-'))
        .take(if canonical.contains('-') { 2 } else { 1 })
        .collect();
    let names = canonical
        .chars()
        .map(|character| symbol_words::listed_names(character).len())
        .max()
        .unwrap_or(1);
    for &hyphen in &hyphens {
        for name in 0..names {
            for said in [Said::Whole, Said::Words, Said::Letters] {
                let words = expand_symbols(canonical, hyphen, name, said);
                push_unique_alias(&mut aliases, &canonical_lower, &words.join(" "));
            }
        }
    }
    // A recognizer can spell out the stem but write the extension, or vice versa.
    if let Some((stem, ext)) = canonical.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
        && !stem.ends_with(symbol_words::is_symbol)
        && stem.chars().any(|c| c != '.' && symbol_words::is_symbol(c))
        && ext.chars().all(char::is_alphanumeric)
    {
        for &hyphen in &hyphens {
            let mut words = expand_symbols(stem, hyphen, 0, Said::Whole);
            if let Some(last) = words.last_mut() {
                last.push('.');
                last.push_str(ext);
                push_unique_alias(&mut aliases, &canonical_lower, &words.join(" "));
            }
        }
        if let Some(dot) = symbol_words::word('.') {
            push_unique_alias(
                &mut aliases,
                &canonical_lower,
                &format!("{stem} {dot} {ext}"),
            );
        }
    }
    aliases
}

fn has_symbol(name: &str) -> bool {
    name.chars().any(symbol_words::is_symbol)
}

pub fn spells_without_symbol(name: &str) -> bool {
    if name.chars().count() < 3
        || !name.chars().all(char::is_alphanumeric)
        || name.chars().all(char::is_numeric)
    {
        return false;
    }
    spoken_words(name).iter().any(|part| {
        part.chars().count() >= 3
            && !part.chars().all(char::is_numeric)
            && !is_english_or_plural(part)
    })
}

/// Splits camel case into lowercase words. Repeated `.`, `-`, `_` or `/`
/// between letters or digits count as one spoken symbol.
pub fn spoken_tokens(text: &str) -> Vec<String> {
    spoken_token_spans(text)
        .map(|(_, token)| token.chars().flat_map(char::to_lowercase).collect())
        .collect()
}

pub fn spoken_token_spans(text: &str) -> impl Iterator<Item = (Range<usize>, &str)> {
    let mut chars = text.char_indices().peekable();
    std::iter::from_fn(move || {
        loop {
            let (start, mut prev) = chars.next()?;
            if !prev.is_alphanumeric() {
                let name = match prev {
                    '-' => Some(symbol_words::DASH),
                    '/' => symbol_words::listed_names('/').into_iter().last(),
                    '.' | '_' => symbol_words::word(prev),
                    _ => None,
                };
                let Some(name) = name else { continue };
                while chars.next_if(|&(_, c)| c == prev).is_some() {}
                if let Some(&(end, next)) = chars.peek()
                    && next.is_alphanumeric()
                    && text[..start].ends_with(char::is_alphanumeric)
                {
                    return Some((start..end, name));
                }
                continue;
            }
            while let Some(&(at, ch)) = chars.peek() {
                if !ch.is_alphanumeric() {
                    break;
                }
                if ch.is_uppercase() {
                    let lower_follows = text[at + ch.len_utf8()..].starts_with(char::is_lowercase);
                    if (prev.is_lowercase() && (at - start > prev.len_utf8() || lower_follows))
                        || (prev.is_uppercase() && lower_follows)
                    {
                        break;
                    }
                }
                chars.next();
                prev = ch;
            }
            let end = chars.peek().map_or(text.len(), |&(at, _)| at);
            return Some((start..end, &text[start..end]));
        }
    })
}

fn push_part(part: &str, said: Said, words: &mut Vec<String>) {
    if part.is_empty() {
        return;
    }
    match said {
        Said::Letters if part.len() <= 3 && part.chars().all(|c| c.is_ascii_alphabetic()) => {
            words.extend(part.chars().map(|c| c.to_ascii_lowercase().to_string()));
        }
        Said::Words => words.extend(spoken_words(part).into_iter().map(str::to_lowercase)),
        Said::Whole | Said::Letters => words.push(part.to_lowercase()),
    }
}

fn spoken_words(part: &str) -> Vec<&str> {
    let characters: Vec<(usize, char)> = part.char_indices().collect();
    let mut words = Vec::new();
    let mut start = 0;
    for index in 1..characters.len() {
        let (offset, character) = characters[index];
        let previous = characters[index - 1].1;
        let lower_follows = characters
            .get(index + 1)
            .is_some_and(|(_, next)| next.is_lowercase());
        if previous.is_numeric() != character.is_numeric()
            || (previous.is_lowercase() && character.is_uppercase())
            || (previous.is_uppercase() && character.is_uppercase() && lower_follows)
        {
            words.push(&part[start..offset]);
            start = offset;
        }
    }
    words.push(&part[start..]);
    words
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::super::Writing;
    use super::super::corrector::tests::streamed;
    use super::*;

    #[rstest]
    #[case(&["I use .NET dot", "com"], "I use .NET dot com")]
    #[case(&["I use", ".NET", "dot com"], "I use .NET dot com")]
    #[case(&["I use", ".NET", "today"], "I use.NET today")]
    #[case(&["open report", ".pdf"], "open report.pdf")]
    fn a_written_period_stands_apart_in_a_listed_phrase(
        #[case] pieces: &[&str],
        #[case] expected: &str,
    ) {
        let vocabulary = compile(
            &["use.NET"],
            PersonalRules::new(vec![".NET dot com".into()], vec![]),
        );
        let pieces: Vec<_> = pieces.iter().map(|&piece| (piece, None)).collect();
        assert_eq!(streamed(&pieces, &vocabulary, Writing::Commands), expected);
    }

    #[test]
    fn checked_correction_bounds_personal_fuzzy_and_accumulated_output() {
        let check = |bytes| if bytes > 16 { Err("too large") } else { Ok(()) };
        let personal = VocabularyMatcher::compile(
            &[],
            PersonalRules::new(vec![], vec![("x".into(), "y".repeat(32))]),
        )
        .unwrap();
        assert_eq!(personal.correct_checked("x", &check), Err("too large"));
        assert_eq!(personal.correct("x"), Some("y".repeat(32)));

        let fuzzy =
            VocabularyMatcher::compile(&[], PersonalRules::new(vec!["kubernetes".into()], vec![]))
                .unwrap();
        assert_eq!(
            fuzzy.correct_checked("kubernets rocks!!", &check),
            Err("too large")
        );

        let combined = VocabularyMatcher::compile(
            &[Term {
                canonical: "aria-stt".into(),
                priority: 1,
            }],
            PersonalRules::new(vec![], vec![("x".into(), "y".repeat(8))]),
        )
        .unwrap();
        assert_eq!(
            combined.correct_checked("aria-stt x", &check),
            Err("too large")
        );
        assert_eq!(
            combined.correct("aria-stt x"),
            Some(format!("aria-stt {}", "y".repeat(8)))
        );
    }

    #[test]
    fn a_term_that_ends_in_a_persian_question_mark_takes_only_its_own() {
        let vocabulary = VocabularyMatcher::new(["خوبی؟"]).unwrap();

        for heard in ["خوبی؟", "خوبی؟؟", "خوبی؟؟ بله"] {
            assert_eq!(vocabulary.correct(heard), None, "{heard}");
        }
    }

    #[test]
    fn a_spoken_project_name_and_a_sentence_can_share_the_last_dot() {
        let vocabulary = VocabularyMatcher::new(["example.org."]).unwrap();
        assert_eq!(
            vocabulary.correct("use example dot org dot.").as_deref(),
            Some("use example.org.")
        );
        assert_eq!(vocabulary.correct("use example.org.."), None);
    }

    #[test]
    fn canonical_lists_correct_structural_forms_without_fuzzy_matching() {
        let vocabulary = VocabularyMatcher::new(["aria-stt", "Cargo.toml", "kubernetes"]).unwrap();
        assert_eq!(vocabulary.term_count(), 3);
        assert_eq!(
            vocabulary.correct("aria dash stt and cargo dot toml"),
            Some("aria-stt and Cargo.toml".into())
        );
        assert_eq!(vocabulary.correct("kubernets"), None);
    }

    #[rstest]
    #[case::hyphen_names_a_dash("aria hyphen stt", "aria-stt")]
    #[case::camel_case_part_as_words("open app delegate dot swift", "open AppDelegate.swift")]
    #[case::acronym_part_as_words("html parser dot swift", "HTMLParser.swift")]
    fn spoken_forms_type_the_stored_name(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary =
            VocabularyMatcher::new(["aria-stt", "AppDelegate.swift", "HTMLParser.swift"]).unwrap();
        assert_eq!(vocabulary.correct(heard).as_deref(), Some(typed));
    }

    #[rstest]
    #[case::spelled_letters("aria s t t")]
    #[case::words_alone("app delegate swift")]
    fn a_form_with_no_symbol_word_stays_as_heard(#[case] heard: &str) {
        let vocabulary = VocabularyMatcher::new(["aria-stt", "AppDelegate.swift"]).unwrap();
        assert_eq!(vocabulary.correct(heard), None);
    }

    #[rstest]
    #[case::hyphen_after_a_capital("Aria hyphen kit", "aria-kit")]
    #[case::extension_in_capitals("main dot RS", "main.rs")]
    fn dictated_names_keep_the_stored_casing(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary = VocabularyMatcher::new(["aria-kit", "main.rs"]).unwrap();
        let corrected = vocabulary
            .correct_spoken(heard, Writing::Commands)
            .map(|c| c.text);
        assert_eq!(corrected.as_deref(), Some(typed));
    }

    #[rstest]
    #[case::joined_by_the_recognizer("open appdelegate.swift", "open AppDelegate.swift")]
    #[case::other_casing("ARIA-kit.", "aria-kit.")]
    fn a_written_name_takes_the_stored_casing(#[case] heard: &str, #[case] typed: &str) {
        let vocabulary = VocabularyMatcher::new(["AppDelegate.swift", "aria-kit"]).unwrap();
        assert_eq!(vocabulary.correct(heard).as_deref(), Some(typed));
    }

    #[rstest]
    #[case::inside_a_hyphen_join("My-Aria-Kit")]
    #[case::after_a_slash("src/Main.rs")]
    #[case::before_a_dot_join("Main.rs.bak")]
    fn a_name_inside_a_longer_written_name_stays_as_heard(#[case] heard: &str) {
        let vocabulary = VocabularyMatcher::new(["aria-kit", "main.rs"]).unwrap();
        assert_eq!(vocabulary.correct(heard), None);
    }

    #[test]
    fn names_that_differ_only_by_case_keep_the_heard_casing() {
        let vocabulary = VocabularyMatcher::new(["aria-kit", "Aria-Kit"]).unwrap();
        assert_eq!(vocabulary.correct("ARIA-kit"), None);
        assert_eq!(vocabulary.correct("aria dash kit"), None);
    }

    #[test]
    fn canonical_lists_accept_empty_input_and_reject_invalid_names() {
        let vocabulary = VocabularyMatcher::new(std::iter::empty::<&str>()).unwrap();
        assert_eq!(vocabulary.term_count(), 0);
        assert_eq!(vocabulary.correct("unchanged"), None);
        for invalid in ["", " padded", "padded ", "bad\nname", "bad\0name"] {
            assert!(matches!(
                VocabularyMatcher::new([invalid]),
                Err(MatchError::InvalidName)
            ));
        }
        assert!(matches!(
            VocabularyMatcher::new(["é".repeat(MAX_NAME_BYTES / 2 + 1)]),
            Err(MatchError::InvalidName)
        ));
    }

    #[test]
    fn a_canonical_list_stops_reading_at_the_term_bound() {
        let consumed = std::cell::Cell::new(0);
        let terms = (0..MAX_TERMS + 2).map(|_| {
            consumed.set(consumed.get() + 1);
            "aria-stt"
        });

        assert!(matches!(
            VocabularyMatcher::new(terms),
            Err(MatchError::TooLarge)
        ));
        assert_eq!(consumed.get(), MAX_TERMS + 1);
    }

    #[test]
    fn path_names_keep_the_sources_a_view_serves() {
        let part = |name: &str| {
            [Term {
                canonical: name.to_owned(),
                priority: 1,
            }]
        };
        let (alpha, beta) = (Slot::FIRST, Slot::new(1).unwrap());
        let table = NameTable::default()
            .with_part(
                alpha,
                &part("alpha-kit"),
                &[],
                usize::MAX,
                &CancelToken::never(),
            )
            .and_then(|table| {
                table.with_part(
                    beta,
                    &part("beta-kit"),
                    &[],
                    usize::MAX,
                    &CancelToken::never(),
                )
            })
            .unwrap();

        let view = table
            .matcher(Holders::of(beta))
            .with_path_names([""; 0], usize::MAX)
            .unwrap();

        assert_eq!(
            view.correct("open beta dash kit").as_deref(),
            Some("open beta-kit")
        );
        assert_eq!(view.correct("open alpha dash kit"), None);
    }

    #[test]
    fn path_names_count_toward_the_limit() {
        let room = VocabularyMatcher::default()
            .with_path_names(["crates"], usize::MAX)
            .unwrap()
            .estimated_bytes();
        let fits = VocabularyMatcher::default().with_path_names(["crates", "Crates"], room);
        assert!(fits.is_ok());
        assert!(matches!(
            VocabularyMatcher::default().with_path_names(["crates", "src"], room),
            Err(MatchError::TooLarge)
        ));
    }

    #[test]
    fn a_vocabulary_past_the_snapshot_bound_is_refused() {
        let terms = (0..20_000).map(|index| format!("project{index:05}-{}-stt", "x".repeat(230)));

        assert!(matches!(
            VocabularyMatcher::new(terms),
            Err(MatchError::TooLarge)
        ));
    }

    fn pairs(learned: &[(&str, &str)]) -> PersonalRules {
        let learned = learned
            .iter()
            .map(|(spoken, target)| ((*spoken).to_owned(), (*target).to_owned()))
            .collect();
        PersonalRules::new(vec![], learned)
    }

    #[test]
    fn a_matcher_favors_its_personal_words_and_no_project_names() {
        let personal = PersonalRules::new(vec!["Qwen".into(), "db2".into()], vec![]);

        let matcher = compile(&["aria-kit"], personal);

        assert_eq!(
            matcher.favored().iter().collect::<Vec<_>>(),
            ["Qwen", "db2"]
        );
        assert_eq!(VocabularyMatcher::default().favored().iter().count(), 0);
    }

    fn compile(names: &[&str], personal: PersonalRules) -> VocabularyMatcher {
        let terms: Vec<_> = names
            .iter()
            .map(|name| Term {
                canonical: (*name).to_owned(),
                priority: 1,
            })
            .collect();
        VocabularyMatcher::compile(&terms, personal).expect("valid vocabulary")
    }

    #[test]
    fn project_matches_do_not_create_filename_boundaries() {
        let matcher = compile(
            &["cache"],
            PersonalRules::new(vec!["Cargo.toml".into()], vec![]),
        );
        for text in ["cache(cargo.toml)", "(cargo.toml)cache"] {
            assert_eq!(matcher.correct(text), None, "{text}");
        }
        assert_eq!(
            matcher.correct("cache (cargo.toml)").as_deref(),
            Some("cache (Cargo.toml)")
        );
    }

    #[test]
    fn structural_aliases_preserve_punctuation_and_original_bytes() {
        let matcher = compile(
            &["aria-stt", "Cargo.toml", "écho-stt"],
            PersonalRules::default(),
        );
        assert_eq!(
            matcher.correct("Look: ARIA dash S T T; cargo dot toml!"),
            Some("Look: aria-stt; Cargo.toml!".to_owned())
        );
        assert_eq!(
            matcher.correct("écho\t dash   stt 😊"),
            Some("écho-stt 😊".to_owned())
        );
        assert_eq!(matcher.correct("aria dot stt"), None);
        let matcher = compile(&["CI/CD"], PersonalRules::default());
        assert_eq!(
            matcher.correct("run c i slash c d"),
            Some("run CI/CD".to_owned())
        );
        assert_eq!(matcher.correct("run c i c d"), None);
        assert_eq!(matcher.correct("xaria dash stt aria dash sttx"), None);
    }

    #[rstest]
    #[case::spoken_after_the_pair("Arya dash kit", "aria-kit")]
    #[case::with_the_hyphen_word("open arya hyphen kit", "open aria-kit")]
    #[case::a_pair_of_two_words("a ria dash kit", "aria-kit")]
    #[case::written_by_the_recognizer("Arya-kit", "aria-kit")]
    #[case::the_pair_alone("Arya said", "aria said")]
    fn a_name_matches_what_a_pair_corrects(#[case] heard: &str, #[case] typed: &str) {
        let matcher = compile(&["aria-kit"], pairs(&[("arya", "aria"), ("a ria", "aria")]));
        let corrected = matcher
            .correct_spoken(heard, Writing::Commands)
            .map(|c| c.text);
        assert_eq!(corrected.as_deref(), Some(typed));
        assert_eq!(matcher.correct(heard).as_deref(), Some(typed));
    }

    #[test]
    fn a_name_keeps_its_own_form_over_a_pair() {
        let matcher = compile(&["aria-kit", "arya-kit"], pairs(&[("arya", "aria")]));
        assert_eq!(
            matcher.correct("arya dash kit").as_deref(),
            Some("arya-kit")
        );
    }

    #[test]
    fn the_bound_keeps_one_respelling_of_each_word() {
        let mut learned = vec![("arya".to_owned(), "aria".to_owned())];
        learned.extend((0..4).map(|index| (format!("kit{index}"), "kit".to_owned())));
        let matcher = compile(&["aria-kit"], PersonalRules::new(vec![], learned));
        assert_eq!(
            matcher.correct("arya dash kit").as_deref(),
            Some("aria-kit")
        );
        assert_eq!(
            matcher.correct("aria dash kit0").as_deref(),
            Some("aria-kit")
        );
    }

    #[rstest]
    #[case::equal_priority(1, None)]
    #[case::higher_priority(2, Some("aria-kit"))]
    fn names_settle_a_shared_respelling_as_they_settle_their_own_forms(
        #[case] priority: u32,
        #[case] typed: Option<&str>,
    ) {
        let terms = [
            Term {
                canonical: "aria-kit".into(),
                priority,
            },
            Term {
                canonical: "arya-kid".into(),
                priority: 1,
            },
        ];
        let personal = pairs(&[("arya", "aria"), ("kit", "kid")]);
        let matcher = VocabularyMatcher::compile(&terms, personal).unwrap();
        assert_eq!(matcher.correct("arya dash kit").as_deref(), typed);
    }

    #[test]
    fn a_name_without_a_symbol_is_left_to_the_pair() {
        let matcher = compile(&["New York"], pairs(&[("nu", "new")]));
        assert_eq!(matcher.correct("nu york").as_deref(), Some("new york"));
    }

    #[test]
    fn a_pair_inside_a_longer_word_respells_nothing() {
        let matcher = compile(&["xaria-kit"], pairs(&[("arya", "aria")]));
        assert_eq!(matcher.correct("xarya dash kit"), None);
    }

    #[test]
    fn names_still_match_when_their_respellings_do_not_fit() {
        let names: Vec<String> = (0..2048)
            .map(|index| format!("aria-{index:04}{}", "-ab".repeat(47)))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let learned = ["arya", "ariya", "areya", "arria"].map(|spoken| (spoken, "aria"));
        let matcher = compile(&names, pairs(&learned));
        assert_eq!(
            matcher.correct(&names[0].to_uppercase()).as_deref(),
            Some(names[0])
        );
    }

    #[test]
    fn exact_identifiers_and_project_outputs_do_not_enter_personal_fuzzy_matching() {
        let personal = PersonalRules::new(
            vec!["aria-sttt".into()],
            vec![("aria-stt".into(), "wrong".into())],
        );
        let matcher = compile(&["aria-stt"], personal);
        assert_eq!(matcher.correct("aria-stt"), None);
        assert_eq!(matcher.correct("aria dash stt"), Some("aria-stt".into()));
    }

    #[test]
    fn unicode_case_expansion_and_scoped_identifiers_keep_their_boundaries() {
        let matcher = compile(
            &["İstanbul-stt", "@scope/kubernets"],
            PersonalRules::new(vec!["kubernetes".into()], vec![]),
        );
        assert_eq!(
            matcher.correct("İstanbul dash stt!"),
            Some("İstanbul-stt!".into())
        );
        assert_eq!(matcher.correct("@scope/kubernets"), None);
        assert_eq!(matcher.correct("éİstanbul dash stt"), None);
        let matcher = compile(&["to-do", "Cargo.toml"], PersonalRules::default());
        assert_eq!(matcher.correct("I have things to do with cargo toml"), None);
    }

    #[test]
    fn collisions_are_protected_and_specific_scope_wins() {
        let names = ["AppDelegate.swift", "app delegate.swift"];
        let matcher = compile(&names, PersonalRules::default());
        assert_eq!(matcher.correct("app delegate dot swift"), None);
        let matcher = VocabularyMatcher::compile(
            &[
                Term {
                    canonical: names[0].into(),
                    priority: 2,
                },
                Term {
                    canonical: names[1].into(),
                    priority: 1,
                },
            ],
            PersonalRules::default(),
        )
        .unwrap();
        assert_eq!(
            matcher.correct("app delegate dot swift"),
            Some(names[0].into())
        );
        let personal = pairs(&[("aria dash stt", "another")]);
        let matcher = compile(&["aria-stt"], personal);
        assert_eq!(matcher.correct("aria dash stt"), None);
    }

    #[test]
    fn rejected_longer_boundary_does_not_hide_valid_shorter_match() {
        let matcher = compile(&["aria-stt", "aria-stt-extra"], PersonalRules::default());
        assert_eq!(
            matcher.correct("aria dash stt dash extras"),
            Some("aria-stt dash extras".into())
        );
        assert_eq!(
            matcher.correct("aria dash stt dash extra"),
            Some("aria-stt-extra".into())
        );
    }

    #[test]
    fn part_of_a_spoken_form_stays_as_heard() {
        let matcher = compile(&["aria-stt"], PersonalRules::default());
        let words = ["aria", "dash", "stt"];
        for split in 1..words.len() {
            assert_eq!(matcher.correct(&words[..split].join(" ")), None);
            assert_eq!(matcher.correct(&words[split..].join(" ")), None);
        }
        assert_eq!(matcher.correct(&words.join(" ")), Some("aria-stt".into()));
    }

    #[test]
    fn personal_only_snapshot_preserves_pair_order_and_fuzzy_behavior() {
        let personal = PersonalRules::new(
            vec!["db2".into(), "vex16".into()],
            vec![("db two".into(), "db9".into())],
        );
        let matcher = compile(&[], personal);
        assert_eq!(
            matcher.correct("db two and Vexe16"),
            Some("db9 and vex16".into())
        );
    }

    #[test]
    fn a_rebuild_reserves_its_respelling_workspace() {
        let rules = || {
            let pairs = (0..256)
                .map(|n| (format!("heard {n}"), format!("word{n}")))
                .collect();
            PersonalRules::new(vec![], pairs)
        };
        let terms = [Term {
            canonical: "word0-kit".into(),
            priority: 1,
        }];
        let full = VocabularyMatcher::compile(&terms, rules()).unwrap();
        assert_eq!(
            full.correct("heard 0 dash kit").as_deref(),
            Some("word0-kit")
        );
        // Room for the result alone cannot also hold the respelling index.
        let tight = VocabularyMatcher::compile_within(
            &terms,
            rules(),
            full.estimated_bytes(),
            &CancelToken::never(),
        )
        .unwrap();
        assert_eq!(
            tight.correct("word0 dash kit").as_deref(),
            Some("word0-kit")
        );
        assert_ne!(
            tight.correct("heard 0 dash kit").as_deref(),
            Some("word0-kit")
        );
    }

    /// A build never fails where one without respellings fits.
    #[test]
    fn path_names_too_large_beside_respellings_drop_the_respellings() {
        let never = CancelToken::never();
        let rules = || {
            let pairs = (0..64)
                .map(|n| (format!("heard {n}"), format!("word{n}")))
                .collect();
            PersonalRules::new(vec![], pairs)
        };
        let terms: Vec<Term> = (0..64)
            .map(|n| Term {
                canonical: format!("word{n}-kit"),
                priority: 1,
            })
            .collect();
        let respelled = VocabularyMatcher::compile(&terms, rules()).unwrap();
        let index = rules().respellings(usize::MAX, &never).unwrap();
        let room = respelled.estimated_bytes() + index.estimated_bytes();
        let plain = VocabularyMatcher::compile_within(&terms, rules(), room - 1, &never)
            .unwrap()
            .estimated_bytes();
        let folders: Vec<String> = (0..)
            .map(|n| format!("folder{n:04}"))
            .scan(0, |bytes, name| {
                let fits = *bytes <= index.estimated_bytes();
                *bytes += size_of::<String>() + name.len();
                fits.then_some(name)
            })
            .collect();
        let folders: Vec<&str> = folders.iter().map(String::as_str).collect();
        let paths = VocabularyMatcher::default()
            .with_path_names(&folders, usize::MAX)
            .unwrap()
            .estimated_bytes();
        assert!(respelled.estimated_bytes() + paths > room);
        assert!(plain + paths <= room);

        let matcher =
            VocabularyMatcher::compile_paths_within(&terms, &folders, rules(), room, &never)
                .unwrap();
        assert_eq!(
            matcher.correct("word0 dash kit").as_deref(),
            Some("word0-kit")
        );
        assert!(matcher.names_a_path("folder0000"));
        assert_eq!(
            respelled.correct("heard 0 dash kit").as_deref(),
            Some("word0-kit")
        );
        assert_ne!(
            matcher.correct("heard 0 dash kit").as_deref(),
            Some("word0-kit")
        );
    }

    #[test]
    fn a_matcher_compiles_only_within_its_byte_limit() {
        let terms = [Term {
            canonical: "aria-kit".into(),
            priority: 1,
        }];
        let personal = || PersonalRules::new(vec!["db2".into()], vec![]);
        let never = CancelToken::never();
        let bytes = VocabularyMatcher::compile(&terms, personal())
            .unwrap()
            .estimated_bytes();
        assert!(matches!(
            VocabularyMatcher::compile_within(&terms, personal(), bytes - 1, &never),
            Err(MatchError::TooLarge)
        ));
        let fitted = VocabularyMatcher::compile_within(&terms, personal(), bytes, &never).unwrap();
        assert_eq!(fitted.estimated_bytes(), bytes);
    }

    #[test]
    fn path_names_past_the_limit_stop_at_the_first() {
        let read = std::cell::Cell::new(0);
        let names = (0..10_000).map(|index| {
            read.set(read.get() + 1);
            format!("folder{index}")
        });

        let grown = VocabularyMatcher::compile(&[], PersonalRules::default())
            .unwrap()
            .with_path_names(names, 1);

        assert!(matches!(grown, Err(MatchError::TooLarge)));
        assert_eq!(read.get(), 1);
    }

    #[test]
    fn a_term_given_twice_counts_twice() {
        let terms = [
            Term {
                canonical: "main.rs".to_owned(),
                priority: 1,
            },
            Term {
                canonical: "main.rs".to_owned(),
                priority: 1,
            },
        ];

        let matcher = VocabularyMatcher::compile(&terms, PersonalRules::default()).unwrap();

        assert_eq!(matcher.term_count(), 2);
        assert_eq!(
            matcher
                .with_path_names(["src"], usize::MAX)
                .unwrap()
                .term_count(),
            2
        );
    }

    #[test]
    fn a_budget_too_small_for_an_empty_matcher_is_too_large() {
        let built = VocabularyMatcher::compile_within(
            &[],
            PersonalRules::default(),
            0,
            &CancelToken::never(),
        );

        assert!(matches!(built, Err(MatchError::TooLarge)));
    }

    #[test]
    fn a_dictionary_name_takes_no_room_in_the_matcher() {
        let plain = PersonalRules::new(vec!["cargotoml".into()], vec![]);
        let named = PersonalRules::new(vec!["Cargo.toml".into()], vec![]);
        let room = |rules: PersonalRules| {
            VocabularyMatcher::compile(&[], rules)
                .unwrap()
                .estimated_bytes()
        };
        assert_eq!(room(named), room(plain));
    }

    #[test]
    fn cancellable_compilation_checks_cancellation_during_aliases() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let checks = AtomicUsize::new(0);
        let cancel = CancelToken::from_fn(move || checks.fetch_add(1, Ordering::Relaxed) >= 3);
        assert!(matches!(
            VocabularyMatcher::compile_with(
                &[Term {
                    canonical: "aria-stt".into(),
                    priority: 1
                }],
                PersonalRules::default(),
                &cancel,
            ),
            Err(MatchError::Cancelled)
        ));
    }

    #[test]
    fn invalid_and_oversized_vocabularies_fail_instead_of_truncating() {
        assert!(matches!(
            VocabularyMatcher::compile(
                &[Term {
                    canonical: "bad\nname".into(),
                    priority: 0
                }],
                PersonalRules::default()
            ),
            Err(MatchError::InvalidName)
        ));
        assert!(matches!(
            VocabularyMatcher::compile(
                &vec![
                    Term {
                        canonical: "name".into(),
                        priority: 0
                    };
                    MAX_TERMS + 1
                ],
                PersonalRules::default()
            ),
            Err(MatchError::TooLarge)
        ));
    }

    #[test]
    fn non_english_symbolless_project_terms_restore_spelling_while_english_compounds_stay_heard() {
        let matcher = compile(
            &[
                "Kokoro",
                "tokio",
                "ONNX",
                "SileroVad",
                "SpeakingRate",
                "CancelToken",
            ],
            PersonalRules::default(),
        );
        assert_eq!(
            matcher
                .correct("run kokoro on onnx with silero vad")
                .as_deref(),
            Some("run Kokoro on ONNX with SileroVad")
        );
        assert_eq!(
            matcher.correct("switch to Tokio runtime").as_deref(),
            Some("switch to tokio runtime")
        );
        assert_eq!(
            matcher.correct("slow down your speaking rate and cancel token"),
            None
        );
        assert!(is_english_or_plural("Speaking"));
        assert!(is_english_or_plural("tokens"));
        assert!(!is_english_or_plural("Kokoro"));
    }

    #[test]
    fn dictionary_spelling_wins_for_project_terms_without_symbols() {
        let matcher = compile(
            &["tokio", "tokio.rs", "KokoroTts"],
            PersonalRules::new(
                vec!["Tokio".into(), "Tokio.rs".into(), "KokoroTTS".into()],
                vec![],
            ),
        );
        assert_eq!(matcher.correct("use Tokio here"), None);
        assert_eq!(
            matcher.correct("use tokio in Tokio.rs").as_deref(),
            Some("use Tokio in tokio.rs")
        );
        assert_eq!(
            streamed(
                &[("run kokoro", None), ("tts with tokio", None)],
                &matcher,
                Writing::Commands
            ),
            "run KokoroTTS with Tokio"
        );
    }

    #[test]
    fn spoken_tokens_splits_camel_case_collapses_separators_and_keeps_unicode() {
        assert_eq!(spoken_tokens("Cargo.toml."), ["cargo", "dot", "toml"]);
        assert_eq!(spoken_tokens("dash."), ["dash"]);
        assert_eq!(spoken_tokens("foo__bar"), ["foo", "underscore", "bar"]);
        assert_eq!(spoken_tokens("SileroVad"), ["silero", "vad"]);
        assert_eq!(spoken_tokens("HTMLParser"), ["html", "parser"]);
        assert_eq!(spoken_tokens("vex16.rs"), ["vex16", "dot", "rs"]);
        assert_eq!(spoken_tokens("yML"), ["yml"]);
        assert_eq!(spoken_tokens("über"), ["über"]);
    }

    #[test]
    fn non_english_compound_joins_across_streaming_segments() {
        let matcher = compile(&["SileroVad"], PersonalRules::default());
        assert_eq!(
            streamed(
                &[("use silero", None), ("vad here", None)],
                &matcher,
                Writing::Commands
            ),
            "use SileroVad here"
        );
    }

    #[test]
    fn mixed_spoken_separator_and_written_extension_matches() {
        let matcher = compile(
            &["slash-cases.json", "foo_bar.py"],
            PersonalRules::default(),
        );
        assert_eq!(
            matcher.correct("Add a row in slash dash cases.json."),
            Some("Add a row in slash-cases.json.".into())
        );
        assert_eq!(
            matcher.correct("Open slash-cases dot json"),
            Some("Open slash-cases.json".into())
        );
        assert_eq!(
            matcher.correct("Edit foo underscore bar.py"),
            Some("Edit foo_bar.py".into())
        );
    }
}
