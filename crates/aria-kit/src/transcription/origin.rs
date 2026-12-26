#[cfg(feature = "latency-bench")]
use crate::marks;

use super::TranscriptSegment;

#[derive(Clone, Default)]
pub(super) struct Origin {
    #[cfg(feature = "latency-bench")]
    ordinal: u64,
    #[cfg(feature = "latency-bench")]
    sources: Sources,
}

impl Origin {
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

    #[cfg(feature = "latency-bench")]
    pub(super) fn rewrite(&mut self, before: &str, after: &str) {
        if !same_words(before, after) {
            self.sources.pairing = Pairing::Merged;
        }
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn rewrite(&mut self, _: &str, _: &str) {}

    #[cfg(all(
        feature = "latency-bench",
        feature = "silero",
        not(target_family = "wasm")
    ))]
    pub(super) fn keeping(&self, keep: &[bool]) -> Self {
        if self.sources.pairing == Pairing::Merged {
            return self.clone();
        }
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
    /// Zero-based segment index within the operation.
    pub fn ordinal(&self) -> u64 {
        self.origin.ordinal
    }

    /// Word indices in finalization order, before rewrites. Empty for segments
    /// the operation did not finalize.
    pub fn word_ordinals(&self) -> &[u32] {
        &self.origin.sources.ordinals
    }
}

#[cfg(feature = "latency-bench")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Pairing {
    #[default]
    PerWord,
    Merged,
}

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

    /// Words dropped from the text, so no source pairs with one word.
    #[cfg(feature = "latency-bench")]
    pub(crate) fn merge(&mut self) {
        self.pairing = Pairing::Merged;
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(crate) fn merge(&mut self) {}

    /// Without a one-to-one mapping, either side can depend on any source. Keep
    /// all sources on both sides.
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

#[derive(Default)]
pub(super) struct Ordinals {
    #[cfg(feature = "latency-bench")]
    segments: u64,
    #[cfg(feature = "latency-bench")]
    words: u32,
}

impl Ordinals {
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
