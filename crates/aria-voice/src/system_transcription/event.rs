//! What a system transcription announces while it runs.

use std::path::Path;
use std::sync::Arc;

use aria_settings::event::EventEmitter;
use aria_settings::rpc::RpcErrorCode;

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
    /// The session ended without failing, and why. `transcript` is the file
    /// it kept: `None` when it heard nothing, so its file is gone.
    Stopped {
        reason: StopReason,
        transcript: Option<Arc<Path>>,
    },
    /// The session failed, and why. `transcript` as for `Stopped`.
    Failed {
        code: RpcErrorCode,
        transcript: Option<Arc<Path>>,
    },
}

/// Why a session that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Something outside the session ended it: Stop, the daemon shutting
    /// down, or capture.
    Asked,
    /// It heard no speech for the auto-stop time, and ended itself.
    AutoStop,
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
    /// sets it. The label is the speaker tracker's guess, for a follower that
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

/// How loud the Mac's audio is right now, from silent to pinned. About 20
/// a second while a session runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SystemAudioLevel {
    /// 0 at the noise floor, 1 at loud audio.
    pub level: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SystemTranscriptionEvent {
    Stage(SystemTranscriptionStage),
    /// A level that arrives late is worth less than none, so whoever wires
    /// the emitter drops levels a full queue can't take.
    Level(SystemAudioLevel),
}

impl From<SystemTranscriptionStage> for SystemTranscriptionEvent {
    fn from(stage: SystemTranscriptionStage) -> Self {
        Self::Stage(stage)
    }
}

impl From<SystemAudioLevel> for SystemTranscriptionEvent {
    fn from(level: SystemAudioLevel) -> Self {
        Self::Level(level)
    }
}

pub type SystemTranscriptionEventEmitter = EventEmitter<SystemTranscriptionEvent>;

pub const EVENT_THREAD: &str = "aria-transcribe-events";
