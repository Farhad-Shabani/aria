//! What a system transcription announces while it runs.

use std::path::Path;
use std::sync::Arc;

use aria_settings::event::EventEmitter;
use aria_settings::rpc::RpcErrorCode;

use super::flow::FlowSnapshot;
use super::side::Side;
use crate::config::SpeakerConfig;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemTranscriptionStage {
    /// The session was accepted. Capture may still fail to start, which
    /// `Failed` reports.
    Started {
        /// The file the session writes.
        transcript: Arc<Path>,
        speaker_model: SpeakerModel,
    },
    /// What the session follows, may hear, or asks. The first comes right
    /// after `Started`, and each replaces the one before it.
    FlowChanged(FlowSnapshot),
    SegmentTranscribed {
        text: Arc<str>,
        speaker: SegmentSpeaker,
        /// Seconds into the recording, so a follower's clock reads the same
        /// as the transcript file's whenever it attached.
        at_seconds: u64,
        /// How the segment joins the one before it as heard, for a follower
        /// that prints segments as they arrive. `None` from a daemon that does
        /// not say.
        paragraph_join: Option<ParagraphJoin>,
        /// Where the segment shows in the lines. `None` from a daemon that
        /// does not number lines.
        line: Option<LinePlacement>,
    },
    /// Waiting text has set. `lines` replace every line a follower holds from
    /// `from` on, and earlier lines never change. A follower that attaches
    /// while a session runs gets one first, from [`CatchUp`](super::CatchUp).
    LinesRevised {
        from: u32,
        lines: Vec<TranscriptLine>,
    },
    /// A voice turned out to be one already heard. Lines from here on show
    /// it as `into`. Lines already shown keep `from`.
    SpeakerMerged { from: Arc<str>, into: Arc<str> },
    /// The session ended without failing. `transcript` is the file it kept,
    /// or `None` when it kept none.
    Stopped {
        reason: StopReason,
        transcript: Option<Arc<Path>>,
        /// The history entry that names `transcript`, if one does.
        entry: Option<u64>,
        /// It followed a call, and the assistant is to write a note on it.
        note_pending: bool,
        /// No words remain. Also `false` while the final pass could recover words.
        transcript_empty: bool,
    },
    /// The session failed. `transcript` and `entry` as for `Stopped`.
    Failed {
        code: RpcErrorCode,
        transcript: Option<Arc<Path>>,
        entry: Option<u64>,
    },
}

/// Why a session that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// A stop, an answer to a question, or the daemon shutting down ended it.
    Asked,
    /// It heard no speech for [`AUTO_STOP`](super::AUTO_STOP) and ended itself.
    AutoStop,
    CallEnded,
    /// A question kept it from hearing, and nobody answered for
    /// [`AUTO_STOP`](super::AUTO_STOP).
    Unanswered,
}

/// Where a segment shows in the live transcript's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinePlacement {
    /// The line's number, counted from the session's first.
    pub number: u32,
    /// How the segment joins the text before it in that line.
    pub join: ParagraphJoin,
}

/// Who a segment is shown under as it arrives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentSpeaker {
    /// The segment set at once, under this speaker. `None` when unknown.
    Set(Option<Arc<str>>),
    /// The segment waits for the voice track, and a later `LinesRevised`
    /// sets it. The label is the speaker tracker's provisional one, for a follower that
    /// prints segments as they arrive. One that holds lines shows no speaker
    /// until the line sets.
    Tentative(Option<Arc<str>>),
}

impl SegmentSpeaker {
    /// The label to print with the segment as it arrives.
    pub fn label(&self) -> Option<&Arc<str>> {
        match self {
            Self::Set(label) | Self::Tentative(label) => label.as_ref(),
        }
    }
}

/// One line as a follower shows it: a paragraph of the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptLine {
    /// Seconds into the recording.
    pub at_seconds: u64,
    pub label: Option<Arc<str>>,
    pub text: Arc<str>,
}

/// How a segment joined the live transcript's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParagraphJoin {
    Starts,
    Continues,
    /// The line it joined lost the closing mark it ended on.
    TakesBackClosingMark,
}

/// Whether the speaker model was on disk as the session started. Without it
/// the transcript names no speakers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeakerModel {
    Installed,
    Missing,
}

impl SpeakerModel {
    /// Only a file check, so a model that is in place but won't load still
    /// reads as installed.
    pub fn check(config: &SpeakerConfig) -> Self {
        match crate::speaker::check_model(config) {
            Ok(()) => Self::Installed,
            Err(_) => Self::Missing,
        }
    }
}

/// Arrives about 20 times a second while that side is heard.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SideLevel {
    pub side: Side,
    /// 0 at the noise floor, 1 at loud audio.
    pub level: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SystemTranscriptionEvent {
    Stage(SystemTranscriptionStage),
    Level(SideLevel),
}

/// A stage and the session it is about. Two sessions' stages can mix, while one
/// still writes its last words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStage {
    /// Empty from an older daemon that does not assign session IDs.
    pub session_id: Arc<str>,
    pub stage: SystemTranscriptionStage,
}

impl From<SystemTranscriptionStage> for SystemTranscriptionEvent {
    fn from(stage: SystemTranscriptionStage) -> Self {
        Self::Stage(stage)
    }
}

impl From<SideLevel> for SystemTranscriptionEvent {
    fn from(level: SideLevel) -> Self {
        Self::Level(level)
    }
}

pub type SystemTranscriptionEventEmitter = EventEmitter<SystemTranscriptionEvent>;

pub const EVENT_THREAD: &str = "aria-transcribe-events";
