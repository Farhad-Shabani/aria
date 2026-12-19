#[cfg(feature = "latency-bench")]
use std::ops::Range;
#[cfg(feature = "latency-bench")]
use std::sync::Arc;

use aria_kit::transcription::Caret;
use aria_platform::delivery::{DeliveryError, DeliveryOutcome, TextDelivery};

use super::insertion::Word;

/// Byte range in the insertion, excluding spaces between pieces.
#[cfg(feature = "latency-bench")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub piece: u64,
    pub bytes: Range<usize>,
}

#[cfg(feature = "latency-bench")]
pub(super) type Layout = Vec<Placed>;
#[cfg(not(feature = "latency-bench"))]
pub(super) struct Layout;

#[cfg(feature = "latency-bench")]
pub(super) const NO_LAYOUT: Layout = Vec::new();
#[cfg(not(feature = "latency-bench"))]
pub(super) const NO_LAYOUT: Layout = Layout;

#[cfg(feature = "latency-bench")]
#[derive(Debug)]
pub struct Attempt<'a> {
    pub started_ns: u64,
    pub ended_ns: u64,
    pub text: &'a str,
    /// Copies and closing spaces have no layout.
    pub layout: &'a [Placed],
    pub outcome: Result<DeliveryOutcome, &'a DeliveryError>,
}

/// The watch can block an effect before delivery. It receives a record of each
/// attempted write, including failures and refusals.
#[cfg(feature = "latency-bench")]
pub trait DeliveryWatch: Send + Sync {
    fn admit(&self, process: Option<u32>) -> Result<(), DeliveryError>;

    fn now_ns(&self) -> u64;

    fn record(&self, attempt: Attempt<'_>);
}

#[derive(Clone, Default)]
pub(super) struct Watching(#[cfg(feature = "latency-bench")] Option<Arc<dyn DeliveryWatch>>);

impl Watching {
    #[cfg(feature = "latency-bench")]
    pub(super) fn new(watch: Arc<dyn DeliveryWatch>) -> Self {
        Self(Some(watch))
    }

    #[cfg(feature = "latency-bench")]
    pub(super) fn records(&self) -> bool {
        self.0.is_some()
    }

    pub(super) fn type_words<'w>(
        &self,
        words: impl Iterator<Item = Word<'w>>,
        caret: &mut Caret,
    ) -> (String, Layout) {
        let mut text = String::new();
        let mut layout = NO_LAYOUT;
        for word in words {
            let spaced = caret.insert_with(word.text, word.spacing);
            self.place(&mut layout, text.len(), &spaced, &word);
            text.push_str(&spaced);
        }
        (text, layout)
    }

    /// Lays out `typed`, the start of `word` as spaced, `offset` bytes into
    /// a post. A space the spacing put before the word stays out, so the
    /// rest of a piece typed later starts where this part ends.
    #[cfg(feature = "latency-bench")]
    pub(super) fn place(&self, layout: &mut Layout, offset: usize, typed: &str, word: &Word<'_>) {
        let Some(piece) = word.piece.filter(|_| self.records()) else {
            return;
        };
        let start = offset + usize::from(typed.starts_with(' ') && !word.text.starts_with(' '));
        let end = (offset + typed.len()).clamp(start, start + word.text.len());
        layout.push(Placed {
            piece,
            bytes: start..end,
        });
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn place(
        &self,
        _layout: &mut Layout,
        _offset: usize,
        _typed: &str,
        _word: &Word<'_>,
    ) {
    }

    pub(super) fn guarded<D: TextDelivery, T>(
        &self,
        delivery: &D,
        prepared: &D::Prepared,
        effect: impl FnOnce() -> Result<T, DeliveryError>,
    ) -> Result<T, DeliveryError> {
        #[cfg(feature = "latency-bench")]
        if let Some(watch) = &self.0 {
            watch.admit(delivery.target_process(prepared))?;
        }
        #[cfg(not(feature = "latency-bench"))]
        let _ = (delivery, prepared);
        effect()
    }

    pub(super) fn write<D: TextDelivery>(
        &self,
        delivery: &D,
        prepared: &D::Prepared,
        text: &str,
        #[cfg(feature = "latency-bench")] layout: &[Placed],
        #[cfg(not(feature = "latency-bench"))] layout: &Layout,
        write: impl FnOnce() -> Result<DeliveryOutcome, DeliveryError>,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        #[cfg(feature = "latency-bench")]
        if let Some(watch) = &self.0 {
            let started_ns = watch.now_ns();
            let written = watch
                .admit(delivery.target_process(prepared))
                .and_then(|()| write());
            let ended_ns = watch.now_ns();
            watch.record(Attempt {
                started_ns,
                ended_ns,
                text,
                layout,
                outcome: written.as_ref().copied(),
            });
            return written;
        }
        #[cfg(not(feature = "latency-bench"))]
        let _ = (delivery, prepared, text, layout);
        write()
    }
}
