//! Domain values shared by live transcript publication and recent history.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use super::{DictationError, DictationSettings, ExecutionControl};
use crate::speaker::Label;
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{Caret, Spacing};
use aria_platform::delivery::{Application, DeliveryError, Placement, ReturnIntent};

/// `at` gives the audio start even without word timings. Speaker attribution
/// requires `span`.
#[derive(Clone)]
pub struct Utterance<'a> {
    pub text: &'a str,
    pub(crate) speaker: Option<&'a Label>,
    pub(crate) at: u64,
    pub(crate) span: Option<Range<u64>>,
    pub spacing: Spacing,
    #[cfg(feature = "latency-bench")]
    pub(crate) piece: Option<u64>,
}

impl<'a> Utterance<'a> {
    pub(crate) fn new(
        text: &'a str,
        speaker: Option<&'a Label>,
        at: u64,
        span: Option<Range<u64>>,
    ) -> Self {
        Self {
            text,
            speaker,
            at,
            span,
            spacing: Spacing::default(),
            #[cfg(feature = "latency-bench")]
            piece: None,
        }
    }

    pub fn anonymous(text: &'a str) -> Self {
        Self::new(text, None, 0, None)
    }

    #[cfg(feature = "latency-bench")]
    pub(crate) fn with_piece(mut self, piece: u64) -> Self {
        self.piece = Some(piece);
        self
    }
}

/// Where a press's words went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Inserted,
    Copied,
    /// Never typed: the press ended away from its field, and history keeps
    /// the words.
    InHistory,
    /// Never typed, and nothing kept them (history saving is off or failed).
    NotTyped,
}

impl From<aria_platform::delivery::DeliveryOutcome> for DeliveryOutcome {
    fn from(outcome: aria_platform::delivery::DeliveryOutcome) -> Self {
        match outcome {
            aria_platform::delivery::DeliveryOutcome::Inserted => Self::Inserted,
            aria_platform::delivery::DeliveryOutcome::Copied => Self::Copied,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    #[default]
    Nothing,
    /// The pacer types the words a few letters at a time.
    OnPacer,
    /// The field may still be applying the previous insertion.
    OnField,
    /// The person may need to restore focus or clear a selection.
    OnPerson,
}

/// What one post typed, including a retry or a post during completion.
#[derive(Default, Clone, PartialEq, Eq)]
pub struct Paced {
    pub text: String,
    /// Segments whose last letter went out.
    pub segments: usize,
    /// The caret moved, so pacing ended.
    pub moved: bool,
    pub dropped_mark: bool,
}

/// Text a pacing sink accepted and has not typed, spaced as it will type.
#[derive(Clone, PartialEq, Eq)]
pub struct Backlog {
    pub text: String,
    /// The caret may lag behind a pending post. Reuse the last position
    /// only while the target allows the preview.
    pub keep_placement: bool,
}

impl fmt::Debug for Paced {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Paced")
            .field("segments", &self.segments)
            .field("moved", &self.moved)
            .field("dropped_mark", &self.dropped_mark)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Backlog {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Backlog")
            .field("keep_placement", &self.keep_placement)
            .finish_non_exhaustive()
    }
}

/// Where a sink's text went, once any did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivered {
    pub outcome: DeliveryOutcome,
    /// How many words went there. `None` when the whole transcript did.
    pub words: Option<u32>,
}

impl Delivered {
    pub fn with_history(self, record: HistoryRecord) -> Self {
        match (self.outcome, record) {
            (DeliveryOutcome::NotTyped, HistoryRecord::Saved) => Self {
                outcome: DeliveryOutcome::InHistory,
                ..self
            },
            _ => self,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRecord {
    NotSaved,
    Saved,
}

impl HistoryRecord {
    pub fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Saved, _) | (_, Self::Saved) => Self::Saved,
            (Self::NotSaved, Self::NotSaved) => Self::NotSaved,
        }
    }
}

/// How many words a press delivered. Without a count from the press, the
/// count covers the whole text: "see you soon" with no count is 3.
pub fn word_count(delivered: Option<Delivered>, text: &str) -> u32 {
    delivered
        .and_then(|delivered| delivered.words)
        .unwrap_or_else(|| text.split_whitespace().count() as u32)
}

/// The Return a dictation offers once its text landed whole: pressed at
/// most once, and only where the text went. Dropping it presses nothing.
pub struct ReturnOffer {
    /// Where the text went, when the platform can name it.
    application: Option<Application>,
    press: Box<Press>,
}

type Press = dyn FnOnce(ReturnIntent, &CancelToken) -> Result<(), DeliveryError> + Send;

impl ReturnOffer {
    pub(super) fn new(
        application: Option<Application>,
        press: impl FnOnce(ReturnIntent, &CancelToken) -> Result<(), DeliveryError> + Send + 'static,
    ) -> Self {
        Self {
            application,
            press: Box::new(press),
        }
    }

    pub fn application(&self) -> Option<&Application> {
        self.application.as_ref()
    }

    /// Presses Return after the text. Refused once its app left the front,
    /// or, where the field can be read, once that field lost focus or its
    /// caret left the text.
    pub fn press(self, intent: ReturnIntent, cancel: &CancelToken) -> Result<(), DictationError> {
        (self.press)(intent, cancel).map_err(DictationError::from)
    }
}

impl fmt::Debug for ReturnOffer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReturnOffer")
            .finish_non_exhaustive()
    }
}

/// Where the pipeline publishes what it heard. Segments arrive as they
/// finalize. The completion reaches every sink once the decoder has it, even
/// after a later sink failed, so a rejected last insertion still leaves the
/// utterance in history — a sink may see `completed` after its own `segment`
/// returned an error. A sink that persists — a transcript file, the dictation
/// history — reports its write failures here.
///
/// A dictation sink outlives one dictation. It learns of each through
/// `dictation_started`, once the microphone is running and before any text,
/// and clears what one left behind in `dictation_finished`, however it
/// ended. System transcription opens its file before it starts and calls neither.
pub trait TranscriptSink {
    type Error;

    /// Whether it can take text while recording runs. A sink that types
    /// nothing can.
    const STREAMS: bool = true;

    fn dictation_started(
        &mut self,
        _settings: &DictationSettings,
        _control: &Arc<ExecutionControl>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), Self::Error>;

    /// Retry a refused mark only with unsent words. Retrying it alone at
    /// completion can turn a missing mark into a failed press.
    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), Self::Error> {
        self.segment(mark)
    }

    fn completed(&mut self, utterance: Utterance<'_>) -> Result<(), Self::Error>;

    fn completed_with(
        &mut self,
        utterance: Utterance<'_>,
        _posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), Self::Error> {
        self.completed(utterance)
    }

    /// The operation named the engine serving this dictation.
    fn served_by(&mut self, _engine: &'static str) {}

    /// Where the text went, once any did. A sink that types nothing says so.
    fn delivered(&self) -> Option<Delivered> {
        None
    }

    /// The intended app, even if the text went to the clipboard instead.
    fn target_application(&self) -> Option<&Application> {
        None
    }

    /// Only if every word was typed and the target is still in front.
    fn typed_application(&self) -> Option<&Application> {
        None
    }

    /// Report only unsent words, not an insertion still under observation.
    fn held(&self) -> Held {
        Held::Nothing
    }

    /// Time passed: retry queued words, or type those the pacer made due
    /// by `now`.
    fn advance(&mut self, _now: std::time::Instant) -> Result<Paced, Self::Error> {
        Ok(Paced::default())
    }

    /// When [`Self::advance`] next has paced work due, or `None` when nothing
    /// is paced.
    fn next_due(&self, _now: std::time::Instant) -> Option<std::time::Instant> {
        None
    }

    /// `None` unless the sink paces its text.
    fn backlog(&self) -> Option<Backlog> {
        None
    }

    fn placement_revoked(&self) -> bool {
        false
    }

    fn caret(&self) -> Option<Caret> {
        None
    }

    /// Where the next streamed text would land on screen.
    fn placement(&self) -> Option<Placement> {
        None
    }

    /// Where the press's text goes. The press finds its project from it.
    fn destination(&self) -> Option<aria_platform::delivery::Destination> {
        None
    }

    /// The press's project root, once its transcription ends.
    fn set_project(&mut self, _project: Option<&std::path::Path>) {}

    /// The target can differ from the app in front when recording began.
    fn set_application(&mut self, _application: &Application) {}

    /// Only on success, before [`Self::recording_finished`].
    fn typed_into(&mut self, _application: &Application) {}

    /// Return the number of queued segments posted during cleanup, not earlier.
    fn dictation_finished(&mut self, _result: Result<(), &super::DictationError>) -> usize {
        0
    }

    /// The Return the dictation that just finished offers after its text.
    /// `None` once taken, once the next dictation starts, or when it offers
    /// none.
    fn take_return_offer(&mut self) -> Option<ReturnOffer> {
        None
    }

    /// Transcription has ended. `recording` reads the whole recording, from
    /// its first sample, though capture may still be finishing.
    fn recording_finished(
        &mut self,
        _recording: &mut aria_kit::audio::RecordingReader,
        _result: Result<(), &super::DictationError>,
    ) -> HistoryRecord {
        HistoryRecord::NotSaved
    }
}
