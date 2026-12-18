#[cfg(feature = "latency-bench")]
use std::ops::Range;
#[cfg(feature = "latency-bench")]
use std::sync::Arc;

use aria_kit::transcription::Caret;
use aria_platform::delivery::{DeliveryError, DeliveryOutcome, TextDelivery};

use super::insertion::Word;

/// Where one piece of dictated text sits in the text an insertion writes,
/// in bytes. The spaces the cursor adds between pieces belong to none.
#[cfg(feature = "latency-bench")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    pub piece: u64,
    pub bytes: Range<usize>,
}

/// What an insertion laid out, for a watch that records it. Without
/// benchmark support no watch does, and it holds nothing.
#[cfg(feature = "latency-bench")]
pub(super) type Layout = Vec<Placed>;
#[cfg(not(feature = "latency-bench"))]
pub(super) struct Layout;

/// The layout of text no piece laid out: a closing space or a copy.
#[cfg(feature = "latency-bench")]
pub(super) const NO_LAYOUT: Layout = Vec::new();
#[cfg(not(feature = "latency-bench"))]
pub(super) const NO_LAYOUT: Layout = Layout;

/// One call that wrote text to the target, or that the watch refused
/// before it could.
#[cfg(feature = "latency-bench")]
#[derive(Debug)]
pub struct Attempt<'a> {
    /// On the watch's own clock.
    pub started_ns: u64,
    pub ended_ns: u64,
    pub text: &'a str,
    /// Empty for text no piece laid out: a closing space or a copy.
    pub layout: &'a [Placed],
    pub outcome: Result<DeliveryOutcome, &'a DeliveryError>,
}

/// A host's hold on the effects a cursor has on its target. It may refuse
/// an effect before the cursor makes it, and it sees each write once made.
/// It can't make, repeat or change one.
#[cfg(feature = "latency-bench")]
pub trait DeliveryWatch: Send + Sync {
    /// Refuses an effect on `process` before the cursor makes it.
    fn admit(&self, process: Option<u32>) -> Result<(), DeliveryError>;

    /// The clock that stamps each attempt.
    fn now_ns(&self) -> u64;

    fn record(&self, attempt: Attempt<'_>);
}

/// The cursor's watch, when a host set one. Without benchmark support it
/// holds nothing and every effect goes straight to the delivery.
#[derive(Clone, Default)]
pub(super) struct Watching(#[cfg(feature = "latency-bench")] Option<Arc<dyn DeliveryWatch>>);

impl Watching {
    #[cfg(feature = "latency-bench")]
    pub(super) fn new(watch: Arc<dyn DeliveryWatch>) -> Self {
        Self(Some(watch))
    }

    /// Whether a watch records each write, and so needs its layout.
    #[cfg(feature = "latency-bench")]
    pub(super) fn records(&self) -> bool {
        self.0.is_some()
    }

    /// Types `words` at `caret`, laid out for a watch that records the write.
    #[cfg(feature = "latency-bench")]
    pub(super) fn type_words<'w>(
        &self,
        words: impl Iterator<Item = Word<'w>>,
        caret: &mut Caret,
    ) -> (String, Layout) {
        let mut text = String::new();
        let mut layout = Layout::default();
        for word in words {
            let spaced = caret.insert_with(word.text, word.spacing);
            if self.records()
                && let Some(piece) = word.piece
            {
                // Spacing adds at most one space before the text.
                let start = text.len() + usize::from(!spaced.starts_with(word.text));
                layout.push(Placed {
                    piece,
                    bytes: start..start + word.text.len(),
                });
            }
            text.push_str(&spaced);
        }
        (text, layout)
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(super) fn type_words<'w>(
        &self,
        words: impl Iterator<Item = Word<'w>>,
        caret: &mut Caret,
    ) -> (String, Layout) {
        let text = words
            .map(|word| caret.insert_with(word.text, word.spacing))
            .collect();
        (text, Layout)
    }

    /// Has `effect` on `prepared` unless the watch refuses it.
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

    /// Writes `text`, laid out as `layout`, unless the watch refuses it,
    /// and records the attempt either way.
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
