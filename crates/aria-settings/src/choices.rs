//! The checked settings the app, the phone and operations read.

use std::collections::BTreeMap;

use aria_kit::synthesis::SpeakingRate;
use aria_kit::transcription::Language;

use super::{AfterCall, ApplicationOverrides, Choices, Chord, Prompts};
use super::{LlmCleanupTarget, LocalProvider, SettingsError, is_valid_model_id};
use crate::config::AssistantId;
use crate::rpc::RpcErrorCode;
use aria_kit::audio::{AutoStop, SilenceDuration};
use aria_platform::delivery::{OutputMode, PlatformTextDelivery, TextDelivery};
use aria_platform::hotkey::{AriaKey, Combo};

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    pub output_mode: OutputMode,
    pub delivery_mode: DeliveryMode,
    pub silence_duration: SilenceDuration,
    /// `None` leaves a manual recording running until it is stopped.
    pub auto_stop: Option<AutoStop>,
    pub microphone: Microphone,
    pub hold_microphone: bool,
    pub mute_sound: bool,
    /// Return in the app a dictation types into ends it, then sends after
    /// the text.
    pub return_sends: bool,
    /// Dictation types only what an enrolled voice said.
    pub own_voice_only: bool,
    /// Lets the cleanups below run.
    pub cleanup_enabled: bool,
    /// With cleanup on and English selected, drops hesitations and words repeated by accident.
    pub cleanup_fillers: bool,
    /// Applies a spoken self-correction with cleanup on and English selected.
    pub cleanup_backtrack: bool,
    /// Runs the local model, while cleanup is on and one is set.
    pub cleanup_llm_enabled: bool,
    /// Requires `provider_endpoint`.
    pub cleanup_llm_model: Option<String>,
    pub vocabulary_enabled: bool,
    pub vocabulary_dir: Option<super::Directory>,
    pub history_enabled: bool,
    pub history_keep_audio: bool,
    pub transcription_language: Language,
    pub transcription_audio_retention: AudioRetention,
    /// An app's [`ApplicationOverride`](super::ApplicationOverride) can say
    /// otherwise.
    pub transcription_call_alerts: bool,
    pub transcription_after_call: AfterCall,
    /// `None` follows `history_enabled`.
    pub stats_enabled: Option<bool>,
    pub assistant_id: Option<AssistantId>,
    pub assistant_models: BTreeMap<AssistantId, String>,
    /// Questions you speak are sent to Claude to remember facts.
    pub memory_enabled: bool,
    pub prompts: Prompts,
    pub application_overrides: ApplicationOverrides,
    pub aria_key: AriaKey,
    /// Only the Mac app reads these. `None` is off.
    pub ask_shortcut: Option<Shortcut>,
    pub prompt_list_shortcut: Option<Shortcut>,
    pub phone_submits: bool,
    pub stt_language: Language,
    pub tts_rate: SpeakingRate,
    pub provider_endpoint: Option<LocalProvider>,
}

impl Settings {
    pub fn model_id(&self, assistant_id: AssistantId) -> Option<&str> {
        self.assistant_models
            .get(&assistant_id)
            .map(String::as_str)
            .filter(|id| !id.is_empty())
    }

    pub fn cleanup_target(&self) -> Option<LlmCleanupTarget> {
        let model = self.cleanup_llm_model.as_deref()?;
        LlmCleanupTarget::new(self.provider_endpoint.clone()?, model).ok()
    }

    pub(crate) fn validate_assistant_models(&self) -> Result<(), StoreError> {
        for model_id in self.assistant_models.values() {
            if !is_valid_model_id(model_id) {
                return Err(StoreError::InvalidModelId);
            }
        }
        Ok(())
    }

    pub fn resolve_assistant_id(&self) -> AssistantId {
        self.assistant_id.unwrap_or(AssistantId::DEFAULT)
    }

    pub fn is_stats_enabled(&self) -> bool {
        self.stats_enabled.unwrap_or(self.history_enabled)
    }

    /// One shortcut can run only one thing: a chat, the prompt list, or a
    /// prompt. Prompts hold chords only, so a combo can clash only between
    /// the first two.
    pub(crate) fn shares_a_binding(&self) -> bool {
        if self.ask_shortcut.is_some() && self.ask_shortcut == self.prompt_list_shortcut {
            return true;
        }
        let chords: Vec<Chord> = [self.ask_shortcut, self.prompt_list_shortcut]
            .into_iter()
            .flatten()
            .filter_map(Shortcut::chord)
            .chain(
                self.prompts
                    .entries()
                    .iter()
                    .filter_map(|prompt| prompt.chord()),
            )
            .collect();
        chords
            .iter()
            .enumerate()
            .any(|(index, chord)| chords[..index].contains(chord))
    }
}

/// What starts a chat or the prompt list: an Aria key combo, or a chord of
/// the user's own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    Combo(Combo),
    Chord(Chord),
}

impl Shortcut {
    pub fn chord(self) -> Option<Chord> {
        match self {
            Self::Chord(chord) => Some(chord),
            Self::Combo(_) => None,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            output_mode: PlatformTextDelivery::DEFAULT_MODE,
            delivery_mode: DeliveryMode::Streaming,
            silence_duration: SilenceDuration::default(),
            auto_stop: Some(AutoStop::default()),
            microphone: Microphone::Automatic,
            hold_microphone: true,
            mute_sound: true,
            return_sends: true,
            own_voice_only: false,
            cleanup_enabled: true,
            cleanup_fillers: true,
            cleanup_backtrack: true,
            cleanup_llm_enabled: true,
            cleanup_llm_model: None,
            vocabulary_enabled: true,
            vocabulary_dir: None,
            history_enabled: true,
            history_keep_audio: false,
            transcription_language: Language::Automatic,
            transcription_audio_retention: AudioRetention::default(),
            transcription_call_alerts: true,
            transcription_after_call: AfterCall::default(),
            stats_enabled: None,
            assistant_id: None,
            assistant_models: BTreeMap::new(),
            memory_enabled: false,
            prompts: Prompts::default(),
            application_overrides: ApplicationOverrides::default(),
            aria_key: AriaKey::RightOption,
            ask_shortcut: Some(Shortcut::Combo(Combo::Shift)),
            prompt_list_shortcut: Some(Shortcut::Combo(Combo::Command)),
            phone_submits: true,
            stt_language: Language::ENGLISH,
            tts_rate: SpeakingRate::standard(),
            provider_endpoint: None,
        }
    }
}

/// The input device a recording uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Microphone {
    /// An attached phone, else the system default.
    #[default]
    Automatic,
    /// The system default, never a phone.
    SystemDefault,
    /// This device while it's connected, else as `Automatic`.
    Device(MicrophoneId),
}

impl Microphone {
    const AUTOMATIC: &str = "automatic";
    const SYSTEM_DEFAULT: &str = "system_default";

    /// The settings file's spelling.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Automatic => Self::AUTOMATIC,
            Self::SystemDefault => Self::SYSTEM_DEFAULT,
            Self::Device(id) => id.as_str(),
        }
    }
}

impl std::str::FromStr for Microphone {
    type Err = MicrophoneIdError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            Self::AUTOMATIC => Ok(Self::Automatic),
            Self::SYSTEM_DEFAULT => Ok(Self::SystemDefault),
            id => MicrophoneId::new(id).map(Self::Device),
        }
    }
}

/// An input device's id as the capture lists it: `host:device`, such as
/// `coreaudio:BuiltInMicrophoneDevice`. Whether it's connected is the
/// capture's question, not this type's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MicrophoneId(String);

impl MicrophoneId {
    pub fn new(id: &str) -> Result<Self, MicrophoneIdError> {
        match id.split_once(':') {
            Some((host, device)) if !host.is_empty() && !device.is_empty() => {
                Ok(Self(id.to_owned()))
            }
            _ => Err(MicrophoneIdError),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("must be \"automatic\", \"system_default\" or a device id of the form host:device")]
pub struct MicrophoneIdError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeliveryMode {
    #[default]
    Complete,
    Streaming,
}

/// How long Aria keeps a finished session's audio.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AudioRetention {
    #[default]
    UntilFinal,
    /// For 24 hours after the final transcript is saved.
    OneDay,
    /// Until the transcript is deleted.
    WithTranscript,
}

/// Why dictation with some output can't stream here, so it delivers after
/// recording stops. The stored delivery choice stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamingUnavailable {
    /// The clipboard takes the whole text at once.
    Copy,
    /// This platform pastes, so it delivers once.
    Platform,
    /// The speech model decodes only the finished recording.
    Model,
}

/// Each output mode that can't stream under one speech engine, with why. A
/// client looks up the output it shows, so a change to it shows at once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamingSupport(Vec<StreamingUnavailableOutput>);

/// An output mode that can't stream, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamingUnavailableOutput {
    pub output_mode: OutputMode,
    pub reason: StreamingUnavailable,
}

impl StreamingSupport {
    /// Under the engine the settings name and this platform's delivery.
    pub fn of(choices: &Choices) -> Self {
        Self::new(choices.stt_streams(), PlatformTextDelivery::STREAMS)
    }

    /// Under an engine and a delivery that each can or can't stream.
    pub fn new(engine_streams: bool, delivery_streams: bool) -> Self {
        OutputMode::ALL
            .iter()
            .filter_map(|&output| {
                let reason = if output == OutputMode::Copy {
                    StreamingUnavailable::Copy
                } else if !delivery_streams {
                    StreamingUnavailable::Platform
                } else if !engine_streams {
                    StreamingUnavailable::Model
                } else {
                    return None;
                };
                Some(StreamingUnavailableOutput {
                    output_mode: output,
                    reason,
                })
            })
            .collect()
    }

    pub fn unavailable(&self, output: OutputMode) -> Option<StreamingUnavailable> {
        self.0
            .iter()
            .find(|entry| entry.output_mode == output)
            .map(|entry| entry.reason)
    }

    pub fn iter(&self) -> impl Iterator<Item = StreamingUnavailableOutput> + '_ {
        self.0.iter().copied()
    }
}

impl FromIterator<StreamingUnavailableOutput> for StreamingSupport {
    fn from_iter<I: IntoIterator<Item = StreamingUnavailableOutput>>(entries: I) -> Self {
        Self(entries.into_iter().collect())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(
        "model IDs must be at most 200 bytes, contain no whitespace or control characters, and not start with a dash"
    )]
    InvalidModelId,

    #[error("one shortcut is set for two things")]
    BindingInUse,

    #[error("settings could not be read or written")]
    Settings(#[from] SettingsError),

    /// Nothing is written over an edit in progress.
    #[error("fix settings.toml first")]
    FileInvalid(#[source] SettingsError),

    #[error("settings.toml kept changing; try again")]
    ChangedRecently,
}

impl From<&StoreError> for RpcErrorCode {
    fn from(error: &StoreError) -> Self {
        match error {
            StoreError::FileInvalid(_) => Self::SettingsInvalid,
            StoreError::BindingInUse
            | StoreError::InvalidModelId
            | StoreError::Settings(SettingsError::Invalid { .. } | SettingsError::Parse(_)) => {
                Self::InvalidRequest
            }
            StoreError::ChangedRecently | StoreError::Settings(SettingsError::Locked { .. }) => {
                Self::Busy
            }
            StoreError::Settings(SettingsError::ReadOnly { .. }) => Self::PermissionDenied,
            StoreError::Settings(
                SettingsError::Io { .. }
                | SettingsError::TooLarge { .. }
                | SettingsError::InvalidUtf8 { .. }
                | SettingsError::NotAFile { .. }
                | SettingsError::TornRead { .. }
                | SettingsError::UnknownKey(_)
                | SettingsError::SerializedTooLarge
                | SettingsError::Encode { .. }
                | SettingsError::Freeze(_)
                | SettingsError::Thread(_)
                | SettingsError::KeyAndAlias { .. },
            ) => Self::Internal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn under(settings: &str) -> StreamingSupport {
        StreamingSupport::of(crate::testing::file(settings).choices())
    }

    fn whole() -> StreamingSupport {
        under("[stt]\nbackend = \"whisper-candle\"\n")
    }

    #[test]
    fn copy_never_streams() {
        assert_eq!(
            whole().unavailable(OutputMode::Copy),
            Some(StreamingUnavailable::Copy)
        );
    }

    #[test]
    fn only_an_engine_that_decodes_the_finished_recording_stops_streaming() {
        let insert = OutputMode::Insert;
        let platform = (!PlatformTextDelivery::STREAMS).then_some(StreamingUnavailable::Platform);
        let reason = |settings| under(settings).unavailable(insert);

        assert_eq!(
            whole().unavailable(insert),
            platform.or(Some(StreamingUnavailable::Model))
        );
        assert_eq!(reason("[stt]\nbackend = \"parakeet\"\n"), platform);
        assert_eq!(
            reason("[stt]\nbackend = \"parakeet-mlx\"\ninterpreter = \"/usr/bin/python3\"\n"),
            platform.or(Some(StreamingUnavailable::Model))
        );
        assert_eq!(
            reason("[stt]\nbackend = \"whisper-candle\"\nruns_on = \"server\"\n"),
            platform,
            "the server's engine decides, not the local one kept for later"
        );
    }
}
