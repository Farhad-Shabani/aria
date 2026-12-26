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
    pub(super) spelling: Option<Spelling>,
    /// What a claimed span types: a term's spelling, a spoken form's, a
    /// number's digits, or joined words.
    pub(super) claim: Option<Cow<'a, str>>,
    /// What the word types where a spoken symbol joins it to another word
    /// that has one, as a number's digits do: "two dot five" → `2.5`.
    pub(super) joined: Option<Cow<'a, str>>,
    /// The known name the word types, or makes once a version joins on:
    /// "P two" types `P2`, and "V thirteen" types `V 13` until "dot five".
    pub(super) known_name: Option<KnownName>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Spelling {
    Whole,
    SharedMark,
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

    /// Like [`defer_at`](Self::defer_at), but defers the whole claim `at`
    /// falls inside, as "by the by" read as `BTW`.
    pub(super) fn defer_claims_at(&mut self, at: usize) {
        let claim = self
            .words
            .iter()
            .find(|word| word.claim.is_some() && word.span.start < at && at < word.span.end);
        self.defer_at(claim.map_or(at, |word| word.span.start));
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

/// Each word's parts, or `None` for a word an earlier step claimed: no
/// later step reads it.
pub(super) fn unclaimed_parts<'t>(text: &'t str, words: &[Word<'_>]) -> Vec<Option<Parts<'t>>> {
    words
        .iter()
        .map(|word| {
            word.claim
                .is_none()
                .then(|| Parts::of(&text[word.span.clone()]))
        })
        .collect()
}

/// Whether the text ends on a word no step claimed, with no punctuation
/// after it.
pub(super) fn ends_bare(parts: &[Option<Parts<'_>>]) -> bool {
    parts
        .last()
        .and_then(Option::as_ref)
        .is_some_and(|last| last.trail.is_empty())
}

/// The unclaimed words from `start` on that read on from each other, in
/// lowercase. One space parts two, as in a dictionary word's spoken form,
/// so a word the dictionary lists is typed its way first.
pub(super) fn said_from<'p>(
    text: &'p str,
    words: &'p [Word<'_>],
    parts: &'p [Option<Parts<'_>>],
    start: usize,
) -> impl Iterator<Item = &'p str> {
    let part = |index: usize| parts.get(index)?.as_ref();
    (start..words.len()).map_while(move |index| {
        let part_now = part(index)?;
        let reads_on = index == start
            || part(index - 1).is_some_and(|before| {
                let between = &text[words[index - 1].span.end..words[index].span.start];
                before.trail.is_empty() && part_now.lead.is_empty() && between == " "
            });
        reads_on.then_some(part_now.core.as_str())
    })
}

impl<'a> Word<'a> {
    pub(super) fn plain(span: Range<usize>) -> Self {
        Self {
            span,
            spelling: None,
            claim: None,
            joined: None,
            known_name: None,
        }
    }

    pub(super) fn claimed(span: Range<usize>, typed: Cow<'a, str>) -> Self {
        Self {
            claim: Some(typed),
            ..Self::plain(span)
        }
    }

    pub(super) fn spelled(span: Range<usize>, typed: &'a str, shared_mark: bool) -> Self {
        Self {
            spelling: Some(if shared_mark {
                Spelling::SharedMark
            } else {
                Spelling::Whole
            }),
            ..Self::claimed(span, Cow::Borrowed(typed))
        }
    }

    pub(super) fn typed<'s>(&'s self, text: &'s str) -> &'s str {
        self.claim.as_deref().unwrap_or(&text[self.span.clone()])
    }
}
