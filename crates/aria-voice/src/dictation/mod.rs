//! Domain types for push-to-talk operations.

use std::fmt;
use std::time::Duration;

use crate::stt::Language;
use aria_kit::audio::{AutoStop, Inputs, SilenceDuration};
use aria_settings::DeliveryMode;

mod application;
mod caret;
mod cursor;
mod event;
mod execution;
mod level;
pub(crate) mod llm;
mod names;
#[cfg(target_os = "macos")]
mod output;
#[cfg(test)]
mod own_voice_eval;
mod pipeline;
mod preview;
mod primary_speaker;
mod resolve;
mod rewrites;
pub mod subscribers;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;
mod transcripts;
mod undo;
mod unvoiced;

pub use aria_platform::delivery::OutputMode;
pub use cursor::Cursor;
#[cfg(feature = "latency-bench")]
pub use cursor::{Attempt, DeliveryWatch, Placed};
pub use event::{
    CaptionSnapshot, DictationEvent, DictationEventEmitter, EVENT_THREAD, GhostSnapshot,
};
pub use event::{
    CapturedMicrophone, DictationStage, HeardSpeaker, Loudness, RecordingDevice, RecordingOrigin,
    VocabularyReadiness,
};
pub use execution::{
    ActiveDictation, DictationCoordinator, DictationError, DictationExecutor, DictationPolicy,
    DictationPolicyError, EscapeRule, Executed, ExecutionControl, PressAudio, Transcribed,
};
pub use level::MicLevel;
use level::meter;
pub use llm::{LlmCleanup, LlmCleanupError};
pub use names::{FixedNames, PressNames, VocabularyLookup, VocabularyOutcome};
pub use pipeline::DictationPipeline;
pub use rewrites::{Cleanup, Rewrites};
pub use transcripts::{
    Backlog, Delivered, DeliveryOutcome, DictationDelivery, DictationHistory, FinishedPress, Held,
    HistoryRecord, Paced, PressOutcome, ReturnOffer, TargetApplication, Typed, TypingOutcome,
    Utterance, delivered_words, word_count,
};
pub use undo::Undo;

/// Names one recording for as long as the daemon that took it runs. What
/// `Stop` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecordingId(pub u64);

impl fmt::Display for RecordingId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{}", self.0)
    }
}

/// Whether a recording may silence other apps' sound. Only a person at the
/// machine wants that, so tests and harness runs never do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoundMuting {
    Never,
    Allowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopMode {
    OnSilence,
    Manual,
}

/// Where a requested dictation's transcript goes besides back to the caller.
/// Only a delivered one is typed, so only it takes typing overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationRoute {
    /// Each `None` mode comes from the app in front's overrides, else the settings.
    Deliver(aria_settings::DictationOverrides),
    TranscriptOnly,
    HistoryOnly,
}

impl From<DictationRoute> for TranscriptRoute {
    fn from(route: DictationRoute) -> Self {
        match route {
            DictationRoute::Deliver(_) => Self::Deliver,
            DictationRoute::TranscriptOnly => Self::TranscriptOnly,
            DictationRoute::HistoryOnly => Self::HistoryOnly,
        }
    }
}

/// Where a dictation's transcript goes besides back to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptRoute {
    /// Type or copy. History skips confirmed delivery into Aria itself.
    Deliver,
    /// Not typed and not saved.
    TranscriptOnly,
    /// Not typed, but saved to history.
    HistoryOnly,
}

impl TranscriptRoute {
    pub fn delivers(self) -> bool {
        self == Self::Deliver
    }

    pub fn saves(self) -> bool {
        self != Self::TranscriptOnly
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProjectChoice {
    #[default]
    Default,
    Folder(aria_settings::Directory),
    Off,
}

/// How a press finds its project, once settings apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectLookup {
    /// The project of the app in front, else `fallback`'s.
    InFront {
        fallback: Option<aria_settings::Directory>,
    },
    Folder(aria_settings::Directory),
    Off,
}

impl ProjectLookup {
    /// The folder this lookup uses without asking the app in front.
    pub fn folder(&self) -> Option<&aria_settings::Directory> {
        match self {
            Self::InFront { fallback } => fallback.as_ref(),
            Self::Folder(folder) => Some(folder),
            Self::Off => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationRequest {
    pub stop_mode: StopMode,
    pub route: DictationRoute,
    pub project: ProjectChoice,
    /// A dictation the Mac's own microphone started, such as a wake word,
    /// stays on the Mac.
    pub inputs: Inputs,
}

impl DictationRequest {
    pub fn new(stop_mode: StopMode) -> Self {
        Self {
            stop_mode,
            route: DictationRoute::Deliver(aria_settings::DictationOverrides::default()),
            project: ProjectChoice::Default,
            inputs: Inputs::Any,
        }
    }
}

use crate::history::HistorySource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationSettings {
    pub history_enabled: bool,
    pub history_keep_audio: bool,
    pub stats_enabled: bool,
    pub mute_sound: bool,
    /// Return in the app the text goes to ends recording, then sends.
    pub return_sends: bool,
    pub stt_language: Language,
    pub output_mode: OutputMode,
    pub delivery_mode: DeliveryMode,
    pub stop_mode: StopMode,
    pub inputs: Inputs,
    pub silence_duration: SilenceDuration,
    pub auto_stop: Option<AutoStop>,
    pub own_voice_only: bool,
    pub cleanup: Cleanup,
    pub route: TranscriptRoute,
    pub project: ProjectLookup,
    /// The app in front as dictation was admitted.
    pub application: Option<aria_platform::delivery::Application>,
    pub target: aria_platform::delivery::TargetPolicy,
    /// Where the recording came from, as history records it.
    pub source: HistorySource,
}

impl DictationSettings {
    /// Whether the app in front at admission has Aria switched off.
    pub fn application_excluded(&self) -> bool {
        self.target.excludes(self.application.as_ref())
    }

    /// Prose or commands, by the app in front at admission.
    pub fn writing(&self) -> aria_kit::transcription::Writing {
        application::writing(self.application.as_ref())
    }

    pub(crate) fn correction<'a>(
        &'a self,
        vocabulary: Option<&'a aria_kit::transcription::layer::vocabulary::VocabularyMatcher>,
    ) -> rewrites::CorrectionSettings<'a> {
        rewrites::CorrectionSettings {
            cleanup: &self.cleanup,
            vocabulary,
            writing: self.writing(),
            language: &self.stt_language,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationResult {
    pub text: String,
    /// The speaker model matched the recording to an enrolled owner.
    pub own_voice: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationTally {
    /// Words in the whole final text.
    pub words: u32,
    /// The recording's length, pauses included.
    pub recorded: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationOutcome {
    Completed(DictationResult),
    StopAccepted,
}
