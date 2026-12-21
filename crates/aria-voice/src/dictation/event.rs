//! What a dictation run announces.

use std::sync::Arc;

use super::level::MicLevel;
use crate::speaker::SpeakerName;
use aria_kit::audio::{InputDeviceId, RecordingIssue};
use aria_platform::delivery::{Placement, Rect};
use aria_settings::DeliveryMode;
use aria_settings::event::EventEmitter;
use aria_settings::rpc::RpcErrorCode;

use super::transcripts::{Delivered, DeliveryOutcome};
use super::{DictationResult, RecordingId, TranscriptRoute};

/// Where a press has got to. A failure names its category from the same
/// vocabulary the transport and the logs use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationStage {
    /// The recording scope is open. The id is what a stop names,
    /// `origin` is what records it, `delivery` is how the press delivers:
    /// Complete where it can't stream, and `route` is where its text goes.
    Recording {
        id: RecordingId,
        origin: RecordingOrigin,
        delivery: DeliveryMode,
        route: TranscriptRoute,
    },
    /// Capture is live, from `microphone`. Follows `Recording` once capture
    /// starts.
    Capturing {
        id: RecordingId,
        microphone: CapturedMicrophone,
    },
    /// The press's project names changed readiness. A press without a
    /// project sends none.
    Vocabulary {
        id: RecordingId,
        readiness: VocabularyReadiness,
    },
    /// The recording turned too quiet, or audible again after. A recording
    /// audible from the start sends none.
    Loudness {
        id: RecordingId,
        loudness: Loudness,
    },
    Transcribing,
    Delivering,
    /// Where the text went, none for a transcript-only press, and how much
    /// of it there was.
    Delivered {
        outcome: Option<DeliveryOutcome>,
        words: u32,
        recording_issue: Option<RecordingIssue>,
    },
    Cancelled,
    Failed {
        code: RpcErrorCode,
        recording_issue: Option<RecordingIssue>,
    },
    /// Another speaker started, announced before any of their words are
    /// typed.
    SpeakerChanged(HeardSpeaker),
    /// A finalized segment, and the enrolled voice the press so far sounds
    /// like.
    SegmentTranscribed {
        text: Arc<str>,
        speaker: Option<SpeakerName>,
    },
    /// One per streamed segment after the sink releases it. A single post
    /// can deliver several segments before the field displays them.
    SegmentDelivered,
    /// Once when typing needs the person to restore focus or clear a selection.
    /// A slow field alone never prompts the person.
    SegmentQueued,
    /// Aria skipped a held or automatic Return. Follows the terminal stage.
    ReturnDropped,
    Undone {
        id: RecordingId,
    },
    UndoRefused {
        id: RecordingId,
    },
}

/// What records a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingOrigin {
    /// This machine's capture: its own microphone, or the attached phone.
    Local,
    /// A paired device records it on its own microphone and plays its own
    /// cue. `None` when an older client named no device.
    Remote(Option<RecordingDevice>),
}

/// What a live recording captures from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapturedMicrophone {
    /// An input device.
    Device { id: InputDeviceId },
    /// Audio pushed in as it arrives.
    Pushed,
    /// Audio recorded earlier, such as a replay.
    Prerecorded,
    /// A remote recording: the device records it itself.
    Remote(RecordingDevice),
}

impl CapturedMicrophone {
    /// A remote recording's microphone. One whose device goes unnamed shows
    /// as prerecorded, which a pill draws without a glyph.
    pub fn remote(device: Option<RecordingDevice>) -> Self {
        device.map_or(Self::Prerecorded, Self::Remote)
    }
}

/// A paired device that makes a remote recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingDevice {
    Phone,
    Watch,
}

/// Where a press's project names stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabularyReadiness {
    /// A part of the project has no names yet.
    Loading,
    /// Every part is ready, and at least one kept a name.
    Ready,
    /// Every part is ready, and none kept a name.
    Empty,
}

/// Whether a recording's microphone is loud enough to hear speech.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loudness {
    /// Nothing over -50 dBFS in any 100 ms since the recording began, a
    /// second or more in.
    TooQuiet,
    /// Louder since. A recording turns too quiet at most once.
    Audible,
}

/// What a press does with the current speaker's words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeardSpeaker {
    /// Too little is heard yet to tell who is speaking.
    Undecided,
    /// Their words are typed, named when the speaker is enrolled.
    Typed(Option<SpeakerName>),
    /// Their words are not typed: the press types only the owner's.
    KeptOut,
}

impl DictationStage {
    pub fn delivered(delivered: Option<Delivered>, result: &DictationResult) -> Self {
        Self::Delivered {
            outcome: delivered.map(|delivered| delivered.outcome),
            words: super::word_count(delivered, &result.text),
            recording_issue: result.recording_issue,
        }
    }

    /// How a press that did not deliver ends. A cancellation ends quietly,
    /// not as a failure.
    pub fn ended_by(code: RpcErrorCode, recording_issue: Option<RecordingIssue>) -> Self {
        match code {
            RpcErrorCode::Cancelled => Self::Cancelled,
            code => Self::Failed {
                code,
                recording_issue,
            },
        }
    }

    /// The one spelling of a stage, so its readers cannot drift apart.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Recording { .. } => "recording",
            Self::Capturing { .. } => "capturing",
            Self::Vocabulary { .. } => "vocabulary",
            Self::Loudness { .. } => "loudness",
            Self::Transcribing => "transcribing",
            Self::Delivering => "delivering",
            Self::Delivered { .. } => "delivered",
            Self::Cancelled => "cancelled",
            Self::Failed { .. } => "failed",
            Self::SegmentTranscribed { .. } => "segment transcribed",
            Self::SegmentDelivered => "segment delivered",
            Self::SegmentQueued => "segment queued",
            Self::ReturnDropped => "return dropped",
            Self::Undone { .. } => "undone",
            Self::UndoRefused { .. } => "undo refused",
            Self::SpeakerChanged(..) => "voice heard",
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct CaptionSnapshot {
    pub recording: RecordingId,
    pub finalized: Arc<str>,
    pub provisional: Arc<str>,
    pub ended: bool,
}

impl CaptionSnapshot {
    /// A caption with no words in it: before the first, or after the last.
    pub(super) fn empty(recording: RecordingId, ended: bool) -> Self {
        Self {
            recording,
            finalized: Arc::from(""),
            provisional: Arc::from(""),
            ended,
        }
    }
}

impl std::fmt::Debug for CaptionSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CaptionSnapshot")
            .field("recording", &self.recording)
            .field("ended", &self.ended)
            .finish_non_exhaustive()
    }
}

/// The preview may include a posted prefix to keep the remaining text aligned.
#[derive(Clone, PartialEq)]
pub struct GhostSnapshot {
    pub recording: RecordingId,
    pub text: Arc<str>,
    /// Where `text` starts.
    pub placement: Option<Placement>,
    /// Aria has posted this many Unicode scalars from the start of `text`.
    /// The field may not show them yet.
    pub typed_scalars: u32,
}

impl std::fmt::Debug for GhostSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GhostSnapshot")
            .field("recording", &self.recording)
            .field("placement", &self.placement)
            .field("typed_scalars", &self.typed_scalars)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DictationEvent {
    Stage(DictationStage),
    Caption(CaptionSnapshot),
    Ghost(GhostSnapshot),
    RecordingCaret {
        recording: RecordingId,
        caret: Option<Rect>,
    },
    /// How loud the microphone is, while one is recording.
    Level(MicLevel),
}

impl From<DictationStage> for DictationEvent {
    fn from(stage: DictationStage) -> Self {
        Self::Stage(stage)
    }
}

impl From<CaptionSnapshot> for DictationEvent {
    fn from(caption: CaptionSnapshot) -> Self {
        Self::Caption(caption)
    }
}

impl From<GhostSnapshot> for DictationEvent {
    fn from(ghost: GhostSnapshot) -> Self {
        Self::Ghost(ghost)
    }
}

impl From<MicLevel> for DictationEvent {
    fn from(level: MicLevel) -> Self {
        Self::Level(level)
    }
}

pub type DictationEventEmitter = EventEmitter<DictationEvent>;

pub const EVENT_THREAD: &str = "aria-dictation-events";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancellation_is_not_announced_as_failure() {
        assert_eq!(
            DictationStage::ended_by(RpcErrorCode::Cancelled, Some(RecordingIssue::Gap)),
            DictationStage::Cancelled
        );
        assert_eq!(
            DictationStage::ended_by(RpcErrorCode::TranscriptionFailed, None),
            DictationStage::Failed {
                code: RpcErrorCode::TranscriptionFailed,
                recording_issue: None
            }
        );
    }

    #[test]
    fn a_caption_snapshot_debugs_without_its_words() {
        for ended in [false, true] {
            let caption = CaptionSnapshot {
                recording: RecordingId(42),
                finalized: Arc::from("private finalized words"),
                provisional: Arc::from("private provisional words"),
                ended,
            };
            let debug = format!("{caption:?}");
            assert!(!debug.contains("private"));
        }
    }

    #[test]
    fn a_ghost_snapshot_debugs_without_its_words() {
        let ghost = GhostSnapshot {
            recording: RecordingId(42),
            text: Arc::from("private unconfirmed words"),
            typed_scalars: 0,
            placement: Some(Placement {
                caret: aria_platform::delivery::Rect {
                    x: 10.0,
                    y: 20.0,
                    width: 1.0,
                    height: 16.0,
                },
                field: None,
                font: Some(aria_platform::delivery::Font {
                    name: "Helvetica".to_owned(),
                    size: 13.0,
                }),
            }),
        };
        assert!(!format!("{ghost:?}").contains("private"));
    }
}
