use std::borrow::Cow;
use std::ops::Range;

use super::known_names::KnownName;

/// Whether dictated text starts its dictation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    /// The dictation starts here. "dot env" → `.env`.
    Start,
    /// Words came before, typed or not. "dot env" stays `dot env`.
    MidDictation,
}

/// A span of the text: plain text between spaces or claims, a run of words
/// a step kept whole, or a claim of any length.
#[derive(Clone)]
pub(super) struct Word<'a> {
    pub(super) span: Range<usize>,
    /// What a claimed span types: a term's spelling, a spoken form's, a
    /// number's digits, or joined words.
    pub(super) claim: Option<Cow<'a, str>>,
    /// What the word types where a spoken symbol joins it to another word
    /// that has one, as a number's digits do: "two dot five" → `2.5`.
    pub(super) joined: Option<Cow<'a, str>>,
    /// The known name the word types, or makes once a version joins on:
    /// "P two" types `P2`, and "V thirteen" types `V 13` until "dot five".
    pub(super) name: Option<KnownName>,
}

/// A text's words as the steps so far claimed them, and where more speech
/// may still change them.
pub(super) struct Claimed<'a> {
    /// In order, none overlapping.
    words: Vec<Word<'a>>,
    /// Where the words more speech may still change begin: the text's
    /// length when none may. It only moves earlier, and never inside a span
    /// kept whole.
    deferred_from: usize,
    /// Spans a step decided as one, though it left their words unclaimed.
    /// No cut falls inside one, and no built-in word takes a word of one.
    kept_whole: Vec<Range<usize>>,
}

impl<'a> Claimed<'a> {
    pub(super) fn new(words: Vec<Word<'a>>, len: usize) -> Self {
        Self {
            words,
            deferred_from: len,
            kept_whole: Vec::new(),
        }
    }

    pub(super) fn words(&self) -> &[Word<'a>] {
        &self.words
    }

    /// Takes the words for a step to claim from. The step pushes them back.
    pub(super) fn take_words(&mut self) -> Vec<Word<'a>> {
        std::mem::take(&mut self.words)
    }

    pub(super) fn push(&mut self, word: Word<'a>) {
        debug_assert!(
            self.words
                .last()
                .is_none_or(|last| last.span.end <= word.span.start),
            "words stay in order"
        );
        self.words.push(word);
    }

    pub(super) fn extend(&mut self, words: impl IntoIterator<Item = Word<'a>>) {
        words.into_iter().for_each(|word| self.push(word));
    }

    pub(super) fn deferred_from(&self) -> usize {
        self.deferred_from
    }

    /// Defers the words from `at` on, and the whole of a span kept whole
    /// that `at` falls inside.
    pub(super) fn defer_at(&mut self, at: usize) {
        self.deferred_from = self.deferred_from.min(self.outside_kept_whole(at));
    }

    /// Keeps `span` whole: no cut falls inside it.
    pub(super) fn keep_whole(&mut self, span: Range<usize>) {
        self.kept_whole.push(span);
        self.deferred_from = self.outside_kept_whole(self.deferred_from);
    }

    pub(super) fn is_kept_whole(&self, span: Range<usize>) -> bool {
        self.kept_whole
            .iter()
            .any(|whole| whole.start < span.end && span.start < whole.end)
    }

    fn outside_kept_whole(&self, at: usize) -> usize {
        self.kept_whole
            .iter()
            .filter(|whole| whole.start < at && at < whole.end)
            .map(|whole| whole.start)
            .min()
            .unwrap_or(at)
    }
}

/// One heard word, split from the punctuation around it.
pub(super) struct Parts<'t> {
    pub(super) lead: &'t str,
    /// In lowercase.
    pub(super) core: String,
    pub(super) trail: &'t str,
}

impl<'t> Parts<'t> {
    pub(super) fn of(word: &'t str) -> Self {
        let start = word.find(char::is_alphanumeric).unwrap_or(word.len());
        let end = word
            .char_indices()
            .rfind(|(_, c)| c.is_alphanumeric())
            .map_or(start, |(at, c)| at + c.len_utf8());
        Self {
            lead: &word[..start],
            core: word[start..end].to_lowercase(),
            trail: &word[end..],
        }
    }
}

impl<'a> Word<'a> {
    pub(super) fn plain(span: Range<usize>) -> Self {
        Self {
            span,
            claim: None,
            joined: None,
            name: None,
        }
    }

    pub(super) fn claimed(span: Range<usize>, typed: Cow<'a, str>) -> Self {
        Self {
            span,
            claim: Some(typed),
            joined: None,
            name: None,
        }
    }

    pub(super) fn typed<'s>(&'s self, text: &'s str) -> &'s str {
        self.claim.as_deref().unwrap_or(&text[self.span.clone()])
    }
}
