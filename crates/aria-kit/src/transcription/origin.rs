#[cfg(feature = "latency-bench")]
use crate::marks;

use super::TranscriptSegment;

/// The operation's number for a segment, and for each of its words as it
/// was finalized, which the latency marks name. A rewrite keeps them: they
/// say where the text came from. Empty, and free to carry, in a build that
/// emits no marks.
#[derive(Clone, Default)]
pub(super) struct Origin {
    #[cfg(feature = "latency-bench")]
    ordinal: u64,
    #[cfg(feature = "latency-bench")]
    sources: Sources,
}

impl Origin {
    /// The sources of `after`, a rewrite of `before`, the text of this origin.
    #[cfg(feature = "latency-bench")]
    pub(super) fn sources_of(&self, before: &str, after: &str) -> Sources {
        let pairing = match self.sources.pairing {
            Pairing::PerWord if same_words(before, after) => Pairing::PerWord,
            _ => Pairing::Merged,
        };
        Sources {
            ordinals: self.sources.ordinals.clone(),
            pairing,
        }
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn sources_of(&self, _: &str, _: &str) -> Sources {
        Sources::default()
    }

    /// The ordinals go on pairing with the words of `after`, a rewrite of
    /// `before`, only while each word stays itself, its case and punctuation
    /// aside.
    #[cfg(feature = "latency-bench")]
    pub(super) fn rewrite(&mut self, before: &str, after: &str) {
        if !same_words(before, after) {
            self.sources.pairing = Pairing::Merged;
        }
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn rewrite(&mut self, _: &str, _: &str) {}

    /// The origin of only the words `keep` marks.
    #[cfg(all(
        feature = "latency-bench",
        feature = "silero",
        not(target_family = "wasm")
    ))]
    pub(super) fn keeping(&self, keep: &[bool]) -> Self {
        Self {
            ordinal: self.ordinal,
            sources: Sources {
                ordinals: self
                    .sources
                    .ordinals
                    .iter()
                    .zip(keep)
                    .filter(|(_, kept)| **kept)
                    .map(|(word, _)| *word)
                    .collect(),
                pairing: Pairing::PerWord,
            },
        }
    }

    #[cfg(all(
        not(feature = "latency-bench"),
        feature = "silero",
        not(target_family = "wasm")
    ))]
    #[inline]
    pub(super) fn keeping(&self, _: &[bool]) -> Self {
        Self::default()
    }
}

#[cfg(feature = "latency-bench")]
impl TranscriptSegment {
    /// The operation's number for this segment, counting from 0.
    pub fn ordinal(&self) -> u64 {
        self.origin.ordinal
    }

    /// The operation's number for each word of this segment as it was
    /// finalized, in order. Empty for a segment no operation finalized.
    pub fn word_ordinals(&self) -> &[u32] {
        &self.origin.sources.ordinals
    }
}

/// How ordinals relate to the words of their text.
#[cfg(feature = "latency-bench")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Pairing {
    /// One ordinal per word, in order.
    #[default]
    PerWord,
    /// The whole text came from all of them, in no known pairing.
    Merged,
}

/// The ordinals of the finalized words some text was written from. Empty,
/// and free to carry, in a build that emits no marks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Sources {
    #[cfg(feature = "latency-bench")]
    ordinals: Vec<u32>,
    #[cfg(feature = "latency-bench")]
    pairing: Pairing,
}

impl Sources {
    #[cfg(feature = "latency-bench")]
    pub(crate) fn ordinals(&self) -> &[u32] {
        &self.ordinals
    }

    #[cfg(feature = "latency-bench")]
    pub(crate) fn pairs_per_word(&self) -> bool {
        self.pairing == Pairing::PerWord
    }

    /// These, then `next`'s, for text that goes on with `next`'s words.
    #[cfg(feature = "latency-bench")]
    pub(crate) fn join(&mut self, next: &Self) {
        if next.pairing == Pairing::Merged {
            self.pairing = Pairing::Merged;
        }
        self.ordinals.extend_from_slice(&next.ordinals);
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(crate) fn join(&mut self, _: &Self) {}

    /// Takes the sources of the words from `at` on, for a text of `words`
    /// words. Ordinals that don't pair one to one with those words stay
    /// whole on both sides: either may hold any.
    #[cfg(feature = "latency-bench")]
    pub(crate) fn split_off(&mut self, at: usize, words: usize) -> Self {
        if self.pairing == Pairing::PerWord && self.ordinals.len() == words {
            return Self {
                ordinals: self.ordinals.split_off(at),
                pairing: Pairing::PerWord,
            };
        }
        self.pairing = Pairing::Merged;
        self.clone()
    }
}

/// Numbers the segments and words one operation finalizes.
#[derive(Default)]
pub(super) struct Ordinals {
    #[cfg(feature = "latency-bench")]
    segments: u64,
    #[cfg(feature = "latency-bench")]
    words: u32,
}

impl Ordinals {
    /// Numbers `segment`, which the operation finalizes now, and marks it.
    #[cfg(feature = "latency-bench")]
    pub(super) fn number(&mut self, segment: &mut TranscriptSegment) {
        let count = u32::try_from(segment.text.split_whitespace().count()).unwrap_or(u32::MAX);
        let next = self.words.saturating_add(count);
        segment.origin = Origin {
            ordinal: self.segments,
            sources: Sources {
                ordinals: (self.words..next).collect(),
                pairing: Pairing::PerWord,
            },
        };
        self.segments += 1;
        self.words = next;
        marks::finalized(segment.ordinal(), segment.word_ordinals());
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn number(&mut self, _: &mut TranscriptSegment) {}
}

/// Whether `after` has the words of `before`, one for one in order, with
/// only their case or punctuation changed.
#[cfg(feature = "latency-bench")]
fn same_words(before: &str, after: &str) -> bool {
    let mut after = after.split_whitespace();
    before.split_whitespace().all(|word| {
        after
            .next()
            .is_some_and(|other| letters(word).eq(letters(other)))
    }) && after.next().is_none()
}

#[cfg(feature = "latency-bench")]
fn letters(word: &str) -> impl Iterator<Item = char> + '_ {
    word.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
}
