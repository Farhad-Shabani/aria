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
        /// The tentative live speaker label; the transcript's final rewrite
        /// may settle on another.
        label: Option<Arc<str>>,
        /// Seconds into the recording, so a follower's clock reads the same
        /// as the transcript file's whenever it attached.
        at_seconds: u64,
        /// `None` from a daemon that does not say.
        paragraph_join: Option<ParagraphJoin>,
    },
    /// A voice turned out to be one already heard. Everything `from` was
    /// named is now `into`, in the file and from here on.
    SpeakerMerged { from: Arc<str>, into: Arc<str> },
    /// The session ended as asked.
    Stopped,
    /// The session ended on its own, and why.
    Failed(RpcErrorCode),
}

/// How a segment joined the transcript file's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParagraphJoin {
    Starts,
    Continues,
    /// The file removed the closing mark the open paragraph ended on.
    ContinuesPastClosingMark,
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
