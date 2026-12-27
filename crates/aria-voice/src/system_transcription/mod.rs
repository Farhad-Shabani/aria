//! System transcription: what the machine plays, captured through a Core Audio
//! process tap, and in a call the person's microphone. Both are transcribed
//! continuously into one transcript file.

mod alerts;
mod calls;
mod catch_up;
mod clock;
mod event;
mod flow;
mod folders;
mod interleave;
mod labels;
mod lines;
mod live;
mod openings;
mod paragraphs;
mod repeats;
#[cfg(test)]
mod replay;
mod reserved;
pub mod search;
mod session;
pub mod sessions;
mod side;
mod sink;
mod tap;
mod track;
mod transcript;
pub mod unsaved;
mod your_ear;
mod your_side;

pub use alerts::{AlertedCall, CallAlert, CallAlerts, FIND_SITE_AGAIN, SeenCalls, SiteWaits};
pub use catch_up::CatchUp;
pub use event::{EVENT_THREAD, SystemTranscriptionEventEmitter};
pub use event::{
    LinePlacement, ParagraphJoin, SegmentSpeaker, SessionStage, SideLevel, SpeakerModel,
    StopReason, SystemTranscriptionEvent, SystemTranscriptionStage, TranscriptLine,
};
pub use flow::{
    Answer, Answered, FlowError, FlowSnapshot, MicrophoneState, Question, QuestionKind, SessionFlow,
};
pub use folders::{FolderError, Kept, OutputError, SaveHistory, StartError, TranscriptFolders};
pub use lines::{HeardLine, Transcribed};
pub use openings::Microphone;
pub use paragraphs::GAP_BREAK;
pub use reserved::{Reservation, ReservedAudio};
pub use session::{AUTO_STOP, SessionLanguage, run_session};
pub use side::Side;
pub use sink::{TranscriptFile, Wrote, stamp};
pub use tap::{AudioGate, CaptureEnd, Hears, Listen, RecordedLength, Sound, SystemAudioCapture};

pub use your_ear::YourSideFeed;
pub use your_side::{Erased, YourRecording, YourSideCapture, YourSideEraser, YourSideEvents};

pub use crate::transcript_file::is_same_path;

use aria_primitives::Cause;
use std::path::PathBuf;
use std::sync::Arc;

use crate::stt::TranscriptionError;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};

pub struct SystemTranscriptionStarted {
    pub already_running: bool,
    pub transcript: PathBuf,
    pub saving: TranscriptSaving,
    pub speaker_model: SpeakerModel,
    pub text_only: Option<TextOnly>,
    /// Empty from an older daemon that does not assign session IDs.
    pub session_id: Arc<str>,
}

/// Why a session keeps its text and no audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextOnly {
    /// No client said that the person knows Aria keeps audio.
    NotExplained,
    /// The encrypted storage can't open, as while the Keychain is locked.
    StorageUnavailable,
}

/// What keeps a session's transcript once it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptSaving {
    /// The transcripts folder, with a history entry from the start.
    History,
    /// Unsaved, because **Save history** is off.
    HistoryOff,
    /// Unsaved, because Mac Audio history is full.
    HistoryFull,
    /// The file the caller named, which history never names.
    Output,
}

pub struct SystemTranscriptionStopped {
    pub was_running: bool,
    pub transcript: PathBuf,
}

pub struct SystemTranscriptionSnapshot {
    pub running: bool,
    pub transcript: PathBuf,
    /// For the running session, or one that ended on its own, so a client
    /// that missed Started still sees it. `Installed` otherwise.
    pub speaker_model: SpeakerModel,
    /// How the last session ended, when it ended on its own after Start
    /// answered. `None` while one runs, after Stop, and before any session.
    pub ended: Option<Ended>,
    /// The version of the recording explanation to show before a session
    /// that keeps audio. `None` once the person saw it.
    pub explanation_needed: Option<u32>,
    /// `None` while no session runs, or when it keeps no audio.
    pub audio_saving: Option<sessions::AudioSaving>,
    pub text_only: Option<TextOnly>,
    /// The language the settings ask for, when the model does not support it.
    pub unsupported_language: Option<String>,
    /// The running session's disk is almost full.
    pub is_low_on_space: bool,
    pub flow: Option<FlowSnapshot>,
    /// `None` while a session records.
    pub call_alert: Option<CallAlert>,
}

/// How a session ended on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ended {
    Stopped(StopReason),
    Failed(RpcFailure),
}

#[derive(Debug, thiserror::Error)]
pub enum SystemTranscriptionError {
    #[error("failed to start the system-audio worker")]
    Spawn(#[source] std::io::Error),

    #[error("system-audio capture requires macOS 14.2 or newer")]
    UnsupportedOs,

    #[error(
        "system-audio recording is not permitted; allow it under \
         System Settings > Privacy & Security > Screen & System Audio Recording"
    )]
    PermissionDenied,

    // Boxed: the native cause is a macOS type, and this enum is cross-platform.
    // No source when the fault is a condition, such as an overflowed queue.
    #[error("system-audio capture failed: {operation}")]
    CaptureFailed {
        operation: &'static str,
        #[source]
        source: Option<Cause>,
    },

    #[error("the transcription contains unresolved speech")]
    TranscriptionIncomplete,

    #[error("transcription failed")]
    Transcription(#[source] TranscriptionError),

    #[error("failed to write the transcript file")]
    Transcript(#[source] std::io::Error),
}

impl From<TranscriptionError> for SystemTranscriptionError {
    fn from(error: TranscriptionError) -> Self {
        match error {
            TranscriptionError::Incomplete(_) => Self::TranscriptionIncomplete,
            error => Self::Transcription(error),
        }
    }
}

/// The category a client sees, whether the failure ends a `stop` call or
/// reaches a follower as an event.
impl From<&SystemTranscriptionError> for RpcErrorCode {
    fn from(error: &SystemTranscriptionError) -> Self {
        match error {
            SystemTranscriptionError::UnsupportedOs => Self::SystemTranscriptionUnsupportedOs,
            SystemTranscriptionError::PermissionDenied => Self::SystemTranscriptionPermissionDenied,
            SystemTranscriptionError::Spawn(_) | SystemTranscriptionError::CaptureFailed { .. } => {
                Self::SystemTranscriptionCaptureFailed
            }
            SystemTranscriptionError::TranscriptionIncomplete => Self::TranscriptionIncomplete,
            SystemTranscriptionError::Transcription(_) => Self::TranscriptionFailed,
            SystemTranscriptionError::Transcript(_) => Self::Internal,
        }
    }
}
