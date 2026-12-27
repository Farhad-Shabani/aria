//! Domain values shared by live transcript publication and recent history.

use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::{DictationError, DictationSettings, ExecutionControl};
use crate::speaker::Label;
use aria_kit::audio::RecordingReader;
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{Caret, Spacing};
use aria_platform::delivery::{Application, DeliveryError, Destination, Placement, ReturnIntent};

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

/// Where a press's words went, once history has answered too.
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

/// Where delivery alone put a press's words. Only history knows whether it
/// kept the ones never typed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingOutcome {
    Inserted,
    Copied,
    NotTyped,
}

impl From<aria_platform::delivery::DeliveryOutcome> for TypingOutcome {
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

/// Text a pacing delivery accepted and has not typed, spaced as it will type.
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

/// Where a press's text went, once any did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Delivered {
    pub outcome: DeliveryOutcome,
    /// How many words went there. `None` when the whole transcript did.
    pub words: Option<u32>,
}

/// What a delivery did with its text, before history answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Typed {
    pub outcome: TypingOutcome,
    /// How many words went there. `None` when the whole transcript did.
    pub words: Option<u32>,
}

impl Typed {
    pub fn into_delivered(self, record: HistoryRecord) -> Delivered {
        let outcome = match (self.outcome, record) {
            (TypingOutcome::Inserted, _) => DeliveryOutcome::Inserted,
            (TypingOutcome::Copied, _) => DeliveryOutcome::Copied,
            (TypingOutcome::NotTyped, HistoryRecord::Saved) => DeliveryOutcome::InHistory,
            (TypingOutcome::NotTyped, HistoryRecord::NotSaved) => DeliveryOutcome::NotTyped,
        };
        Delivered {
            outcome,
            words: self.words,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRecord {
    NotSaved,
    Saved,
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

/// The app a successful press was for. It can differ from the app in front
/// when recording began.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetApplication {
    /// Some words were copied or never typed, or the app left the front.
    Intended(Application),
    /// Every word was typed into it, and it is still in front.
    TypedWhole(Application),
}

impl TargetApplication {
    pub fn application(&self) -> &Application {
        match self {
            Self::Intended(application) | Self::TypedWhole(application) => application,
        }
    }
}

/// What a delivery hands over when its press succeeds.
#[derive(Debug, Default)]
pub struct CompletedDelivery {
    pub typed: Option<Typed>,
    pub target: Option<TargetApplication>,
    pub return_offer: Option<ReturnOffer>,
}

/// What a delivery hands over when its press fails or is cancelled.
#[derive(Debug, Default)]
pub struct InterruptedDelivery {
    pub target: Option<Application>,
    /// Queued segments posted during cleanup, not earlier.
    pub flushed: usize,
}

/// Puts a press's text where the person wants it. Outlives one press: each
/// begins with `start`, once the microphone is running and before any text,
/// and ends with one `finish` or `interrupt`. After an error from `segment` or
/// `advance`, only `interrupt` follows.
///
/// The defaults answer for a delivery that takes text at once and never holds
/// any back.
pub trait DictationDelivery {
    type Error: Into<DictationError>;

    /// Whether it can take text while recording runs.
    const STREAMS: bool = true;

    /// Returns where the press's text goes. The press finds its project from
    /// it.
    fn start(
        &mut self,
        _settings: &DictationSettings,
        _control: &Arc<ExecutionControl>,
    ) -> Result<Option<Destination>, Self::Error> {
        Ok(None)
    }

    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), Self::Error>;

    /// Retry a refused mark only with unsent words. Retrying it alone at
    /// completion can turn a missing mark into a failed press.
    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), Self::Error> {
        self.segment(mark)
    }

    /// The whole transcript is known. `posted` hears of each queued post as
    /// it goes out.
    fn completed(
        &mut self,
        utterance: Utterance<'_>,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), Self::Error>;

    /// Where the text went so far, once any did.
    fn typed(&self) -> Option<Typed> {
        None
    }

    /// Report only unsent words, not an insertion still under observation.
    fn held(&self) -> Held {
        Held::Nothing
    }

    /// Time passed: retry queued words, or type those the pacer made due
    /// by `now`.
    fn advance(&mut self, _now: Instant) -> Result<Paced, Self::Error> {
        Ok(Paced::default())
    }

    /// When [`Self::advance`] next has paced work due, or `None` when nothing
    /// is paced.
    fn next_due(&self, _now: Instant) -> Option<Instant> {
        None
    }

    /// `None` unless the delivery paces its text.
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

    fn finish(&mut self) -> CompletedDelivery {
        CompletedDelivery::default()
    }

    fn interrupt(&mut self, _error: &DictationError) -> InterruptedDelivery {
        InterruptedDelivery::default()
    }
}

/// How a press ended, as history records it.
#[derive(Debug)]
pub struct FinishedPress<'a> {
    pub project: Option<&'a Path>,
    pub outcome: PressOutcome<'a>,
}

#[derive(Debug)]
pub enum PressOutcome<'a> {
    Succeeded {
        target: Option<&'a TargetApplication>,
    },
    Failed {
        target: Option<&'a Application>,
        error: &'a DictationError,
    },
}

/// Keeps a record of each press. It hears every segment and the completion
/// before delivery does, so text an app refuses is still on record. Its own
/// failures never fail a press.
///
/// Outlives one press: each begins with `start` and ends with `finish`.
pub trait DictationHistory {
    fn start(&mut self, settings: &DictationSettings);

    /// The operation named the engine serving this press.
    fn served_by(&mut self, engine: &'static str);

    fn segment(&mut self, utterance: Utterance<'_>);

    /// The whole transcript, which replaces the segments. Skipped when
    /// decoding fails.
    fn completed(&mut self, utterance: Utterance<'_>);

    /// `recording` reads the whole recording, from its first sample, though
    /// capture may still be finishing.
    fn finish(
        &mut self,
        recording: &mut RecordingReader,
        press: FinishedPress<'_>,
    ) -> HistoryRecord;
}

/// Keeps nothing.
impl DictationHistory for () {
    fn start(&mut self, _settings: &DictationSettings) {}

    fn served_by(&mut self, _engine: &'static str) {}

    fn segment(&mut self, _utterance: Utterance<'_>) {}

    fn completed(&mut self, _utterance: Utterance<'_>) {}

    fn finish(
        &mut self,
        _recording: &mut RecordingReader,
        _press: FinishedPress<'_>,
    ) -> HistoryRecord {
        HistoryRecord::NotSaved
    }
}
