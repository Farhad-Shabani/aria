use aria_primitives::Cause;
use std::collections::VecDeque;

use crate::cancel::CancelToken;

use super::{Language, TranscriptUpdate, TranscriptionError, check_cancelled};

mod backtrack;
pub use backtrack::Backtrack;
mod built_in_words;
mod claim;
mod content;
pub(super) use content::Content;
mod corrector;
pub use corrector::{SegmentCorrector, Sourced, SourcedEnd, StreamEnd};
mod deferred;
mod disfluencies;
mod known_names;
mod letter_words;
mod letters;
pub use disfluencies::{RemoveHesitations, without_fillers};
mod correction;
mod number_words;
mod numbers;
pub use correction::{Corrected, JoinSymbols, Writing};
pub(super) use letter_words::{hyphenated_letters, is_capital};
pub(super) use number_words::remaining_digits;
pub(super) use numbers::{
    SpokenWords, WrittenNumber, continues_written_number, is_number_prefix, open_number_start,
    retains_meridiem_period, split_number_start, trailing_number_start,
};
mod remainder;
mod removal;
mod repeats;
mod spoken_parts;
pub(super) use remainder::remainder_after;
pub use repeats::RemoveRepeats;
pub(super) use spoken_parts::SpokenParts;
mod symbol_words;
mod symbols;
pub mod vocabulary;
pub use vocabulary::VocabularyMatcher;

#[cfg(test)]
mod tests;

const MAX_GROWTH_BYTES: usize = 64 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("processed transcript grew by more than 64 KiB")]
    TooLarge,
    #[error("a transcription layer failed")]
    Failed(#[source] Cause),
}

pub trait Layer: Send + Sync {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError>;

    fn only<const N: usize>(self, languages: [&str; N]) -> impl Layer
    where
        Self: Sized,
    {
        Only {
            layer: self,
            languages: languages.map(str::trim),
        }
    }

    /// Applies the layer to text heard in `language`, and leaves the text
    /// as it is in a language the layer doesn't
    /// [understand](Self::understands). A
    /// [`Transcription`](super::Transcription) calls this with the language
    /// each operation runs in.
    fn apply_in(
        &self,
        text: &mut String,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if self.understands(language) {
            self.apply(text, cancel)?;
        }
        Ok(())
    }

    /// Whether the layer can rewrite text heard in `language`. Every
    /// language by default. A layer that matches English words, as "um" or
    /// "scratch that", understands only [`Language::is_english`].
    fn understands(&self, _language: &Language) -> bool {
        true
    }

    fn enabled(&self) -> bool {
        true
    }

    /// Gets ready for an `apply` that is coming soon, such as loading a
    /// model while the user still speaks. Returns at once; any work runs
    /// on its own.
    fn prepare(&self) {}
}

struct Only<'a, L, const N: usize> {
    layer: L,
    languages: [&'a str; N],
}

impl<L: Layer, const N: usize> Layer for Only<'_, L, N> {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        self.apply_in(text, &Language::Automatic, cancel)
    }

    fn apply_in(
        &self,
        text: &mut String,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if active(self, language) {
            self.layer.apply_in(text, language, cancel)?;
        }
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        self.languages.iter().any(|code| language.matches(code)) && self.layer.understands(language)
    }

    fn enabled(&self) -> bool {
        N != 0 && self.layer.enabled()
    }

    fn prepare(&self) {
        if self.enabled() {
            self.layer.prepare();
        }
    }
}

pub struct Layered<L, I> {
    pub(super) inner: I,
    pub(super) layer: L,
}

impl<L: Layer, I: Layer> Layered<L, I> {
    pub fn new(inner: I, layer: L) -> Self {
        Self { inner, layer }
    }
}

impl<L: Layer, I: Layer> Layer for Layered<L, I> {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        let max_bytes = growth_limit(text.len());
        checked(&self.inner, text, None, cancel)?;
        checked(&self.layer, text, None, cancel)?;
        check_growth(text.len(), max_bytes)
    }

    fn apply_in(
        &self,
        text: &mut String,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        let max_bytes = growth_limit(text.len());
        checked(&self.inner, text, Some(language), cancel)?;
        checked(&self.layer, text, Some(language), cancel)?;
        check_growth(text.len(), max_bytes)
    }

    fn understands(&self, language: &Language) -> bool {
        active(&self.inner, language) || active(&self.layer, language)
    }

    fn enabled(&self) -> bool {
        self.inner.enabled() || self.layer.enabled()
    }

    fn prepare(&self) {
        self.inner.prepare();
        self.layer.prepare();
    }
}

impl Layer for () {
    fn apply(&self, _text: &mut String, _cancel: &CancelToken) -> Result<(), TranscriptionError> {
        Ok(())
    }

    fn understands(&self, _: &Language) -> bool {
        false
    }

    fn enabled(&self) -> bool {
        false
    }
}

impl<L: Layer> Layer for Option<L> {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        if let Some(layer) = self {
            checked(layer, text, None, cancel)?;
        }
        Ok(())
    }

    fn apply_in(
        &self,
        text: &mut String,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if let Some(layer) = self {
            checked(layer, text, Some(language), cancel)?;
        }
        Ok(())
    }

    fn understands(&self, language: &Language) -> bool {
        self.as_ref().is_some_and(|layer| active(layer, language))
    }

    fn enabled(&self) -> bool {
        self.as_ref().is_some_and(Layer::enabled)
    }

    fn prepare(&self) {
        if let Some(layer) = self {
            layer.prepare();
        }
    }
}

impl<L: Layer> Layer for &L {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        (**self).apply(text, cancel)
    }

    fn apply_in(
        &self,
        text: &mut String,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        (**self).apply_in(text, language, cancel)
    }

    fn understands(&self, language: &Language) -> bool {
        (**self).understands(language)
    }

    fn enabled(&self) -> bool {
        (**self).enabled()
    }

    fn prepare(&self) {
        (**self).prepare();
    }
}

impl Layer for VocabularyMatcher {
    fn apply(&self, text: &mut String, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        let max_bytes = growth_limit(text.len());
        if let Some(corrected) = self.correct_checked(text, &|bytes| {
            check_cancelled(cancel)?;
            check_growth(bytes, max_bytes)
        })? {
            *text = corrected;
        }
        Ok(())
    }
}

pub(super) fn active<L: Layer>(layer: &L, language: &Language) -> bool {
    layer.enabled() && layer.understands(language)
}

fn checked<L: Layer>(
    layer: &L,
    text: &mut String,
    language: Option<&Language>,
    cancel: &CancelToken,
) -> Result<(), TranscriptionError> {
    check_cancelled(cancel)?;
    let applies = match language {
        Some(language) => active(layer, language),
        None => layer.enabled(),
    };
    if !applies {
        return Ok(());
    }
    let max_bytes = growth_limit(text.len());
    match language {
        Some(language) => layer.apply_in(text, language, cancel)?,
        None => layer.apply(text, cancel)?,
    }
    check_cancelled(cancel)?;
    check_growth(text.len(), max_bytes)
}

fn growth_limit(before: usize) -> usize {
    before.saturating_add(MAX_GROWTH_BYTES)
}

fn check_growth(bytes: usize, max_bytes: usize) -> Result<(), TranscriptionError> {
    if bytes > max_bytes {
        return Err(TranscriptionError::Processing(Error::TooLarge));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Output {
    pub text: String,
    pub pending: VecDeque<TranscriptUpdate>,
    pub finished: bool,
    pub retained_from: Option<u64>,
}

impl Output {
    pub(super) fn push<L: Layer>(
        &mut self,
        mut update: TranscriptUpdate,
        layers: &L,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if let TranscriptUpdate::Finalized(segment) = &mut update {
            // Matching stays within one segment. A phrase split across
            // segments would need bounded holdback.
            let mut text = segment.as_str().to_owned();
            checked(layers, &mut text, Some(language), cancel)?;
            segment.rewrite(text.trim());
            if segment.as_str().is_empty() {
                return Ok(());
            }
            if !self.text.is_empty() {
                self.text.push(' ');
            }
            self.text.push_str(segment.as_str());
        }
        self.pending.push_back(update);
        Ok(())
    }
}
