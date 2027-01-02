//! The one list of settings keys. Every table built on the keys, from the
//! phone allowlist to the restart diff, derives from this declaration, so a
//! key that isn't here can't be read, written or shown.

use std::borrow::Cow;
use std::fmt;

use crate::config::{backend, tts_backend, wake_backend};
use aria_platform::delivery::{OutputMode, PlatformTextDelivery, TextDelivery};

/// When a change takes effect: on the next operation, or after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Apply {
    Live,
    Restart,
}

/// Who may write the key. The phone's allowlist is every `Phone` key. A key
/// that picks a network destination or runs code stays `Mac`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Mac,
    Phone,
}

/// Who a key does something for. An app lists only the keys that work where it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Audience {
    Everyone,
    Linux,
    Testing,
}

/// The shape of a key's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Bool,
    Integer,
    Number,
    Text,
    /// Text, with `~` for the home directory.
    Path,
    PathList,
    /// One of these words.
    Choice(&'static [&'static str]),
    /// off, shift, command, or a chord table.
    ShortcutEntry,
    /// `[assistant.models]`: a model ID per assistant.
    Models,
    /// `[prompts.<id>]` tables.
    Prompts,
    /// `[application_overrides."<bundle id>"]` tables.
    Overrides,
}

impl Kind {
    /// A key that holds a table of entries, which `set` never replaces whole.
    pub(crate) fn is_table(self) -> bool {
        match self {
            Self::Models | Self::Prompts | Self::Overrides => true,
            Self::Bool
            | Self::Integer
            | Self::Number
            | Self::Text
            | Self::Path
            | Self::PathList
            | Self::Choice(_)
            | Self::ShortcutEntry => false,
        }
    }
}

pub(super) const OUTPUT_MODES: &[&str] = &["insert", "insert_and_submit", "insert_or_copy", "copy"];
pub(super) const DELIVERY_MODES: &[&str] = &["streaming", "complete"];
const DEFAULT_OUTPUT_MODE: &str = match PlatformTextDelivery::DEFAULT_MODE {
    OutputMode::Insert => "insert",
    OutputMode::InsertAndSubmit => "insert_and_submit",
    OutputMode::InsertOrCopy => "insert_or_copy",
    OutputMode::Copy => "copy",
};
pub(super) const WAKE_BACKENDS: &[&str] = &[wake_backend::OPEN_WAKE_WORD, wake_backend::LIVEKIT];

macro_rules! keys {
    ($($variant:ident: $path:literal, $apply:ident, $scope:ident, $audience:ident, [$($alias:literal),*], $kind:expr, $default:expr, $description:literal;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[allow(
            clippy::enum_variant_names,
            reason = "a variant is named for its path, and one path ends in aria_key"
        )]
        pub enum Key {
            $($variant,)+
        }

        impl Key {
            pub const ALL: &'static [Self] = &[$(Self::$variant,)+];

            /// The dotted TOML path.
            pub fn path(self) -> &'static str {
                match self {
                    $(Self::$variant => $path,)+
                }
            }

            pub fn apply(self) -> Apply {
                match self {
                    $(Self::$variant => Apply::$apply,)+
                }
            }

            pub fn scope(self) -> Scope {
                match self {
                    $(Self::$variant => Scope::$scope,)+
                }
            }

            fn audience(self) -> Audience {
                match self {
                    $(Self::$variant => Audience::$audience,)+
                }
            }

            /// Older dotted paths that load as this key. Only plain renames; a
            /// change of shape can't alias.
            pub(crate) fn aliases(self) -> &'static [&'static str] {
                match self {
                    $(Self::$variant => &[$($alias),*],)+
                }
            }

            pub(crate) fn description(self) -> &'static str {
                match self {
                    $(Self::$variant => $description,)+
                }
            }

            /// What the value is, for the schema and for `aria settings set`.
            pub(crate) fn kind(self) -> Kind {
                match self {
                    $(Self::$variant => $kind,)+
                }
            }

            /// What an absent key takes: the bare word of a `Choice`, a TOML
            /// literal otherwise.
            fn default_text(self) -> Option<&'static str> {
                match self {
                    $(Self::$variant => $default,)+
                }
            }
        }
    };
}

keys! {
    DictationOutputMode: "dictation.output_mode", Live, Phone, Everyone, [], Kind::Choice(OUTPUT_MODES), Some(DEFAULT_OUTPUT_MODE),
        "How text reaches the app in front: insert, insert_and_submit, insert_or_copy or copy.";
    DictationDeliveryMode: "dictation.delivery_mode", Live, Phone, Everyone, [], Kind::Choice(DELIVERY_MODES), Some("streaming"),
        "streaming types as you speak. complete types once recording stops.";
    DictationSilenceDurationMs: "dictation.silence_duration_ms", Live, Mac, Everyone, [], Kind::Integer, Some("1500"),
        "Silence, in ms, that ends a recording that stops on silence. 100 to 10000.";
    DictationAutoStopMs: "dictation.auto_stop_ms", Live, Mac, Everyone, [], Kind::Integer, Some("10000"),
        "Silence, in ms, that ends a tapped recording. 3000 to 60000. 0 is off.";
    DictationMaxRecordingSecs: "dictation.max_recording_secs", Restart, Mac, Everyone, [], Kind::Number, Some("600.0"),
        "The longest one recording may run, in seconds. Must stay under dictation.timeout_secs.";
    DictationTimeoutSecs: "dictation.timeout_secs", Restart, Mac, Everyone, [], Kind::Number, Some("660.0"),
        "The longest a whole dictation may take, in seconds, recording included. At most 660.";
    DictationMicrophone: "dictation.microphone", Live, Mac, Everyone, [], Kind::Text, Some("\"automatic\""),
        "The input device to record on: automatic for an attached iPhone, else the system default; system_default; or a device id from the Mac app. A missing device falls back to automatic.";
    DictationHoldMicrophone: "dictation.hold_microphone", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Keeps the microphone open between dictations, so a word said as you press keeps its start. macOS shows the microphone in use while it's held.";
    DictationMuteSound: "dictation.mute_sound", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Mutes other apps while recording. Apps already using the microphone, such as a call, keep playing.";
    DictationReturnSends: "dictation.return_sends", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Return in the app being dictated into ends recording, then sends after the text.";
    DictationOwnVoiceOnly: "dictation.own_voice_only", Live, Phone, Everyone, [], Kind::Bool, Some("false"),
        "Types only what your enrolled voice said.";
    DictationCleanupEnabled: "dictation.cleanup.enabled", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Runs the cleanups this table turns on. Off, none of them runs.";
    DictationCleanupFillers: "dictation.cleanup.fillers", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Drops \"um\", \"uh\" and words repeated by accident before delivery. English only.";
    DictationCleanupBacktrack: "dictation.cleanup.backtrack", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Applies a spoken self-correction while delivery is complete. English only.";
    DictationCleanupLlmEnabled: "dictation.cleanup.llm.enabled", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Runs the local model. Off keeps its model.";
    DictationCleanupLlmModel: "dictation.cleanup.llm.model", Live, Mac, Everyone, [], Kind::Text, None,
        "The local provider's model that also cleans the text while delivery is complete.";
    DictationVocabularyEnabled: "dictation.vocabulary.enabled", Live, Phone, Everyone, [], Kind::Bool, Some("true"),
        "Adds terms from the project you're working in.";
    DictationVocabularyDir: "dictation.vocabulary.dir", Live, Phone, Everyone, [], Kind::Path, None,
        "The folder whose project dictation uses when the app in front gives none.";
    HistoryEnabled: "history.enabled", Live, Phone, Everyone, [], Kind::Bool, Some("true"),
        "Saves history. Off, a transcript of a call or video waits unsaved until you save or discard it.";
    HistoryKeepAudio: "history.keep_audio", Live, Phone, Everyone, [], Kind::Bool, Some("false"),
        "Keeps audio for saved dictations for up to 24 hours.";
    StatsEnabled: "stats.enabled", Live, Mac, Everyone, [], Kind::Bool, None,
        "Keeps daily usage totals on this device. Follows history.enabled unless set.";
    SystemTranscriptionBackend: "transcription.backend", Live, Mac, Everyone, [], Kind::Choice(backend::STREAMING), None,
        "Transcribes your Mac's audio with an engine that streams.";
    SystemTranscriptionModel: "transcription.model", Live, Mac, Everyone, [], Kind::Path, None,
        "Absent means setup's download for that engine.";
    SystemTranscriptionDevice: "transcription.device", Live, Mac, Everyone, [], Kind::Choice(&["cpu", "gpu"]), None,
        "cpu or gpu. parakeet only.";
    SystemTranscriptionLanguage: "transcription.language", Live, Mac, Everyone, [], Kind::Text, Some("\"auto\""),
        "The language of calls and videos you transcribe: a code such as \"en\" or \"en-us\", or \"auto\" to detect.";
    SystemTranscriptionAudioRetention: "transcription.audio_retention", Live, Mac, Everyone, [], Kind::Choice(&["temporary", "24h", "linked"]), Some("temporary"),
        "When Aria deletes the recording: temporary when the transcript is ready, 24h a day later, or linked when you delete the transcript.";
    SystemTranscriptionCallAlerts: "transcription.call_alerts", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Offers to transcribe when another app is in a call. Nothing is recorded until you accept.";
    SystemTranscriptionAfterCall: "transcription.after_call", Live, Mac, Everyone, [], Kind::Text, Some("\"note\""),
        "Use note for Aria's call note, prompt:<id> for your own prompt, or none to skip sending the transcript to your assistant.";
    AssistantId: "assistant.id", Live, Mac, Everyone, [], Kind::Choice(&["claude-code", "codex", "local-model", "antigravity"]), Some("claude-code"),
        "Who answers `aria ask`: claude-code, codex, local-model, or antigravity.";
    AssistantModels: "assistant.models", Live, Mac, Everyone, [], Kind::Models, None,
        "The model each assistant uses. A missing assistant uses its own default.";
    AssistantWorkdir: "assistant.workdir", Live, Mac, Everyone, [], Kind::Path, None,
        "Where the assistant works. Absent means the caller's directory.";
    AssistantProjectRoots: "assistant.project_roots", Live, Mac, Everyone, [], Kind::PathList, Some("[]"),
        "Folders whose git repos a chat may name.";
    AssistantTimeoutSecs: "assistant.timeout_secs", Live, Mac, Everyone, [], Kind::Number, Some("300.0"),
        "The longest a reply may take, at most 570.";
    MemoryEnabled: "memory.enabled", Live, Mac, Everyone, [], Kind::Bool, Some("false"),
        "Remembers facts you state while asking, and shows them to the assistant later.";
    MemoryExtractModel: "memory.extract_model", Live, Mac, Everyone, [], Kind::Text, Some("\"sonnet\""),
        "The model that extracts facts after a chat.";
    MemoryMaxFactsPerSession: "memory.max_facts_per_session", Live, Mac, Everyone, [], Kind::Integer, Some("10"),
        "The most facts kept from one conversation.";
    MemoryDir: "memory.dir", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/memory\""),
        "Holds the facts, and the pairs learned from chats that fix misheard words.";
    Prompts: "prompts", Live, Mac, Everyone, [], Kind::Prompts, None,
        "What to make of a recording, keyed by id. At most 16, each chord once, listed in file order.";
    ApplicationOverrides: "application_overrides", Live, Mac, Everyone, [], Kind::Overrides, None,
        "Settings for one app, keyed by bundle id: how dictation works while it's in front, and call_alerts, whether Aria offers to transcribe its calls. At most 64.";
    ShortcutsAriaKey: "shortcuts.aria_key", Live, Mac, Everyone, [], Kind::Choice(&["right_option", "fn"]), Some("right_option"),
        "The Aria key: right_option or fn. Tap to dictate, hold to talk.";
    ShortcutsAsk: "shortcuts.ask", Live, Mac, Everyone, [], Kind::ShortcutEntry, Some("\"shift\""),
        "Starts a chat: shift or command held with the Aria key, a chord, or off.";
    ShortcutsPromptList: "shortcuts.prompt_list", Live, Mac, Everyone, [], Kind::ShortcutEntry, Some("\"command\""),
        "Lists the prompts that are on: shift, command, a chord, or off.";
    WakeEnabled: "wake.enabled", Restart, Mac, Everyone, [], Kind::Bool, Some("false"),
        "Starts dictation when you say the wake word. Keeps the microphone open to hear it.";
    WakeBackend: "wake.backend", Restart, Mac, Everyone, [], Kind::Choice(WAKE_BACKENDS), Some(wake_backend::DEFAULT),
        "openwakeword or livekit.";
    WakeModel: "wake.model", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/wakeword/aria.onnx\""),
        "The classifier. livekit has no default.";
    WakeThreshold: "wake.threshold", Restart, Mac, Everyone, [], Kind::Number, Some("0.5"),
        "Detection score from 0 to 1. Higher means fewer false starts.";
    PhoneEnabled: "phone.enabled", Restart, Mac, Everyone, [], Kind::Bool, Some("false"),
        "Takes recordings from your paired iPhone or Apple Watch on the local network.";
    PhonePort: "phone.port", Restart, Mac, Everyone, [], Kind::Integer, Some("9850"),
        "The port it listens on, with mutual TLS.";
    PhoneSubmits: "phone.submits", Live, Mac, Everyone, [], Kind::Bool, Some("true"),
        "Lets a paired iPhone press Return after its text, only where the text went.";
    DeliveryTimeoutSecs: "delivery.timeout_secs", Restart, Mac, Linux, [], Kind::Number, Some("5.0"),
        "The longest typing or pasting a result may take on Linux, for dictation, chats and the phone.";
    SttBackend: "stt.backend", Live, Mac, Everyone, [], Kind::Choice(backend::LOCAL), Some(backend::DEFAULT),
        "whisper, whisper-candle, parakeet, moonshine, nemotron, cohere, tinyasr or parakeet-mlx.";
    SttLanguage: "stt.language", Live, Phone, Everyone, [], Kind::Text, Some("\"en\""),
        "A language code such as \"en\" or \"en-us\", or \"auto\" to detect.";
    SttModel: "stt.model", Live, Mac, Everyone, [], Kind::Text, None,
        "A model file or folder. parakeet-mlx takes a Hugging Face repo ID.";
    SttDevice: "stt.device", Live, Mac, Everyone, [], Kind::Choice(&["auto", "cpu", "gpu"]), Some("auto"),
        "auto, cpu or gpu. parakeet only. auto runs dictation on the gpu on macOS while its model stays loaded, else on the cpu.";
    SttInterpreter: "stt.interpreter", Live, Mac, Everyone, [], Kind::Path, None,
        "A Python with parakeet-mlx installed. parakeet-mlx only, and required there.";
    SttRunsOn: "stt.runs_on", Live, Mac, Everyone, [], Kind::Choice(&["local", "server"]), Some("local"),
        "Where speech recognition runs: local, or server for your paired server.";
    TtsBackend: "tts.backend", Restart, Mac, Everyone, [], Kind::Choice(&[tts_backend::SYSTEM, tts_backend::KOKORO, tts_backend::QWEN]), Some(tts_backend::DEFAULT),
        "The engine that speaks `aria say` and replies: system, kokoro or qwen.";
    TtsRate: "tts.rate", Live, Mac, Everyone, [], Kind::Number, Some("1.0"),
        "A multiplier on the voice's natural pace, 0.25 to 4.";
    TtsFallback: "tts.fallback", Restart, Mac, Everyone, [], Kind::Choice(&["none", "system"]), None,
        "Speaks through the system voice if the model can't load: none or system.";
    TtsSystemVoice: "tts.system.voice", Live, Mac, Everyone, [], Kind::Text, None,
        "One of `say`'s voices on macOS, or espeak-ng's on Linux.";
    TtsKokoroModel: "tts.kokoro.model", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/kokoro/kokoro.onnx\""),
        "The Kokoro model file.";
    TtsKokoroVoices: "tts.kokoro.voices", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/kokoro/voices.bin\""),
        "The archive of every Kokoro voice.";
    TtsKokoroVoice: "tts.kokoro.voice", Live, Mac, Everyone, [], Kind::Text, None,
        "One voice from that archive.";
    TtsQwenModel: "tts.qwen.model", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/qwen/qwen3-tts-0.6b-customvoice\""),
        "The Qwen model folder.";
    TtsQwenTokenizer: "tts.qwen.tokenizer", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/qwen/qwen3-tts-tokenizer\""),
        "The 12 Hz speech tokenizer snapshot.";
    TtsQwenVoice: "tts.qwen.voice", Live, Mac, Everyone, [], Kind::Text, None,
        "A preset voice name.";
    SpeakerModel: "speaker.model", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/wespeaker/en/model.onnx\""),
        "Tells voices apart. Without it, transcripts have no speaker labels.";
    SpeakerSegmentationModel: "speaker.segmentation_model", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/models/pyannote/segmentation-3.0.onnx\""),
        "Estimates who speaks in each audio frame, for Transcription.";
    SpeakerProfilesDir: "speaker.profiles_dir", Restart, Mac, Everyone, [], Kind::Path, Some("\"~/.aria/speakers\""),
        "Enrolled voice profiles.";
    ProviderEndpoint: "provider.endpoint", Live, Mac, Everyone, [], Kind::Text, None,
        "A loopback chat-completions endpoint on this Mac, such as Ollama's. Cleanup's model and the local assistant run on it.";
    CaptureBackend: "capture.backend", Restart, Mac, Testing, [], Kind::Choice(&["microphone", "wav_file"]), Some("microphone"),
        "Testing only. microphone or wav_file.";
    CapturePath: "capture.path", Restart, Mac, Testing, [], Kind::Path, None,
        "Testing only. The WAV file. wav_file only, and required there.";
    CapturePace: "capture.pace", Restart, Mac, Testing, [], Kind::Choice(&["immediate", "realtime"]), None,
        "Testing only. immediate or realtime. wav_file only.";
}

impl Key {
    pub(crate) fn default_value(self) -> serde_json::Value {
        let Some(literal) = self.default() else {
            return serde_json::Value::Null;
        };
        toml_edit::de::from_str::<serde_json::Value>(&format!("value = {literal}"))
            .ok()
            .and_then(|mut table| table.get_mut("value").map(serde_json::Value::take))
            .unwrap_or(serde_json::Value::Null)
    }

    /// The value an absent key takes, as a TOML literal. `None` when absent
    /// means something no single value says, such as "the caller's directory"
    /// or "the engine's own voice".
    pub fn default(self) -> Option<Cow<'static, str>> {
        let text = self.default_text()?;
        Some(match self.kind() {
            Kind::Choice(_) => format!("\"{text}\"").into(),
            Kind::Bool
            | Kind::Integer
            | Kind::Number
            | Kind::Text
            | Kind::Path
            | Kind::PathList
            | Kind::ShortcutEntry
            | Kind::Models
            | Kind::Prompts
            | Kind::Overrides => text.into(),
        })
    }

    /// Whether changing the key does anything for someone using Aria on this system.
    pub(crate) fn is_offered(self) -> bool {
        match self.audience() {
            Audience::Everyone => true,
            Audience::Linux => cfg!(target_os = "linux"),
            Audience::Testing => false,
        }
    }

    /// The key a path names, by its own path or an alias.
    pub(crate) fn from_path(path: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|key| key.path() == path || key.aliases().contains(&path))
    }

    /// The key that picks the engine this one configures.
    pub(crate) fn backend(self) -> Option<Self> {
        let (table, _name) = self.path().split_once('.')?;
        Self::from_path(&format!("{table}.backend"))
    }

    pub(crate) fn segments(self) -> std::str::Split<'static, char> {
        self.path().split('.')
    }
}

impl fmt::Display for Key {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.path())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_path_and_alias_names_one_key() {
        let mut seen = std::collections::HashSet::new();
        for key in Key::ALL {
            for path in std::iter::once(key.path()).chain(key.aliases().iter().copied()) {
                assert!(seen.insert(path), "{path} names two keys");
                assert_eq!(Key::from_path(path), Some(*key), "{path}");
            }
        }
        assert_eq!(Key::from_path("chat.nothing"), None);
    }

    #[test]
    fn only_keys_that_work_here_are_offered() {
        let hidden: Vec<&str> = Key::ALL
            .iter()
            .filter(|key| !key.is_offered())
            .map(|key| key.path())
            .collect();
        let mut expected = vec!["capture.backend", "capture.path", "capture.pace"];
        if !cfg!(target_os = "linux") {
            expected.insert(0, "delivery.timeout_secs");
        }
        assert_eq!(hidden, expected);
    }

    #[test]
    fn every_word_of_a_choice_parses() {
        for key in Key::ALL {
            let Kind::Choice(words) = key.kind() else {
                continue;
            };
            let (table, name) = key.path().rsplit_once('.').expect("a key sits in a table");
            for word in words {
                let text = format!("[{table}]\n{name} = \"{word}\"\n");
                toml_edit::de::from_str::<super::super::SettingsFile>(&text)
                    .unwrap_or_else(|error| panic!("{key} = {word}: {error}"));
            }
        }
    }

    #[test]
    fn the_assistant_choices_are_every_assistant() {
        let names: Vec<&str> = crate::config::AssistantId::ALL
            .iter()
            .map(|id| id.name())
            .collect();
        let Kind::Choice(words) = Key::AssistantId.kind() else {
            panic!("assistant.id is a choice");
        };
        assert_eq!(words, names);
    }

    #[test]
    fn the_runs_on_choices_are_every_place_recognition_runs() {
        let names: Vec<&str> = crate::RunsOn::ALL
            .iter()
            .map(|runs_on| runs_on.name())
            .collect();
        let Kind::Choice(words) = Key::SttRunsOn.kind() else {
            panic!("stt.runs_on is a choice");
        };
        assert_eq!(words, names);
    }

    #[test]
    fn the_stt_device_choices_are_every_stt_device_name() {
        let names: Vec<&str> = crate::SttDeviceName::ALL
            .iter()
            .map(|device| device.name())
            .collect();
        let Kind::Choice(words) = Key::SttDevice.kind() else {
            panic!("stt.device is a choice");
        };
        assert_eq!(words, names);
    }

    #[test]
    fn the_phone_writes_no_destination_or_code_key() {
        let phone: Vec<Key> = Key::ALL
            .iter()
            .copied()
            .filter(|key| key.scope() == Scope::Phone)
            .collect();
        assert_eq!(
            phone,
            [
                Key::DictationOutputMode,
                Key::DictationDeliveryMode,
                Key::DictationOwnVoiceOnly,
                Key::DictationVocabularyEnabled,
                Key::DictationVocabularyDir,
                Key::HistoryEnabled,
                Key::HistoryKeepAudio,
                Key::SttLanguage,
            ]
        );
    }
}
