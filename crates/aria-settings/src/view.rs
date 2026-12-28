//! Shared settings as keys of the settings file: read from the parsed
//! values, and written back as a patch of only the keys that changed.

use std::collections::BTreeMap;
use std::time::Duration;

use super::{ApplicationId, ApplicationOverride, ApplicationOverrides, Prompt, PromptId, Prompts};
use super::{DictationOverrides, LlmCleanupTarget, LocalProvider, Settings};
use aria_kit::synthesis::SpeakingRate;

use super::{
    AriaKeyName, AudioRetentionName, DeliveryModeName, InvalidValue, Key, Keyed, OutputModeName,
    Patch, SettingsError, SettingsFile, ShortcutEntry, invalid,
};
use crate::config::AssistantId;
use aria_kit::audio::{AutoStop, SilenceDuration};

impl Settings {
    pub fn from_file(settings: &SettingsFile) -> Result<Self, SettingsError> {
        let defaults = Self::default();
        let SettingsFile {
            dictation,
            history,
            system_transcription,
            stats,
            stt,
            assistant,
            shortcuts,
            phone,
            prompts,
            application_overrides,
            provider,
            ..
        } = settings;
        let provider_endpoint = provider
            .endpoint
            .as_deref()
            .map(LocalProvider::new)
            .transpose()
            .map_err(|source| invalid(Key::ProviderEndpoint, InvalidValue::Provider(source)))?;
        let cleanup_llm_model = cleanup_llm_model(
            dictation.cleanup.llm.model.as_deref(),
            provider_endpoint.as_ref(),
        )?;
        Ok(Self {
            output_mode: dictation
                .output_mode
                .map_or(defaults.output_mode, Into::into),
            delivery_mode: dictation
                .delivery_mode
                .map_or(defaults.delivery_mode, Into::into),
            silence_duration: match dictation.silence_duration_ms {
                Some(ms) => SilenceDuration::new(Duration::from_millis(ms)).map_err(|source| {
                    invalid(
                        Key::DictationSilenceDurationMs,
                        InvalidValue::SilenceDuration(source),
                    )
                })?,
                None => defaults.silence_duration,
            },
            auto_stop: match dictation.auto_stop_ms {
                Some(AUTO_STOP_OFF) => None,
                Some(ms) => Some(AutoStop::new(Duration::from_millis(ms)).map_err(|source| {
                    invalid(Key::DictationAutoStopMs, InvalidValue::AutoStop(source))
                })?),
                None => defaults.auto_stop,
            },
            microphone: match &dictation.microphone {
                Some(value) => value.parse().map_err(|source| {
                    invalid(Key::DictationMicrophone, InvalidValue::Microphone(source))
                })?,
                None => defaults.microphone,
            },
            hold_microphone: dictation
                .hold_microphone
                .unwrap_or(defaults.hold_microphone),
            mute_sound: dictation.mute_sound.unwrap_or(defaults.mute_sound),
            return_sends: dictation.return_sends.unwrap_or(defaults.return_sends),
            own_voice_only: dictation.own_voice_only.unwrap_or(defaults.own_voice_only),
            cleanup_enabled: dictation
                .cleanup
                .enabled
                .unwrap_or(defaults.cleanup_enabled),
            cleanup_fillers: dictation
                .cleanup
                .fillers
                .unwrap_or(defaults.cleanup_fillers),
            cleanup_backtrack: dictation
                .cleanup
                .backtrack
                .unwrap_or(defaults.cleanup_backtrack),
            cleanup_llm_enabled: dictation
                .cleanup
                .llm
                .enabled
                .unwrap_or(defaults.cleanup_llm_enabled),
            cleanup_llm_model,
            vocabulary_enabled: dictation
                .vocabulary
                .enabled
                .unwrap_or(defaults.vocabulary_enabled),
            vocabulary_dir: dictation
                .vocabulary
                .dir
                .clone()
                .map(super::Directory::new)
                .transpose()
                .map_err(|source| {
                    invalid(Key::DictationVocabularyDir, InvalidValue::Directory(source))
                })?,
            history_enabled: history.enabled.unwrap_or(defaults.history_enabled),
            history_keep_audio: history.keep_audio.unwrap_or(defaults.history_keep_audio),
            transcription_language: match &system_transcription.language {
                Some(language) => language.parse().map_err(|source| {
                    invalid(
                        Key::SystemTranscriptionLanguage,
                        InvalidValue::Language(source),
                    )
                })?,
                None => defaults.transcription_language,
            },
            transcription_audio_retention: system_transcription
                .audio_retention
                .map_or(defaults.transcription_audio_retention, Into::into),
            transcription_call_alerts: system_transcription
                .call_alerts
                .unwrap_or(defaults.transcription_call_alerts),
            transcription_after_call: match &system_transcription.after_call {
                Some(after_call) => after_call.parse().map_err(|source| {
                    invalid(
                        Key::SystemTranscriptionAfterCall,
                        InvalidValue::AfterCall(source),
                    )
                })?,
                None => defaults.transcription_after_call,
            },
            stats_enabled: stats.enabled,
            assistant_id: assistant
                .id
                .as_deref()
                .map(|name| assistant_id(name, Key::AssistantId))
                .transpose()?,
            assistant_models: assistant
                .models
                .iter()
                .map(|(name, model)| Ok((assistant_id(name, Key::AssistantModels)?, model.clone())))
                .collect::<Result<_, SettingsError>>()?,
            memory_enabled: settings.memory.enabled.unwrap_or(defaults.memory_enabled),
            prompts: prompt_list(prompts).map_err(|source| invalid(Key::Prompts, source))?,
            application_overrides: overrides(application_overrides)
                .map_err(|source| invalid(Key::ApplicationOverrides, source))?,
            aria_key: settings.aria_key(),
            ask_shortcut: shortcut(shortcuts.ask, defaults.ask_shortcut, Key::ShortcutsAsk)?,
            prompt_list_shortcut: shortcut(
                shortcuts.prompt_list,
                defaults.prompt_list_shortcut,
                Key::ShortcutsPromptList,
            )?,
            phone_submits: phone.submits.unwrap_or(defaults.phone_submits),
            stt_language: match &stt.language {
                Some(language) => language
                    .parse()
                    .map_err(|source| invalid(Key::SttLanguage, InvalidValue::Language(source)))?,
                None => defaults.stt_language,
            },
            tts_rate: match settings.tts.rate {
                Some(rate) => SpeakingRate::new(rate as f32)
                    .map_err(|source| invalid(Key::TtsRate, InvalidValue::SpeakingRate(source)))?,
                None => defaults.tts_rate,
            },
            provider_endpoint,
        })
    }
}

fn cleanup_llm_model(
    model: Option<&str>,
    provider: Option<&LocalProvider>,
) -> Result<Option<String>, SettingsError> {
    let Some(model) = model else {
        return Ok(None);
    };
    let refused = |value| Err(invalid(Key::DictationCleanupLlmModel, value));
    if provider.is_none() {
        return refused(InvalidValue::NeedsKey(Key::ProviderEndpoint));
    }
    LlmCleanupTarget::check_model(model).map_err(|_| {
        let reason = if model.is_empty() {
            InvalidValue::Empty
        } else {
            InvalidValue::ModelId
        };
        invalid(Key::DictationCleanupLlmModel, reason)
    })?;
    Ok(Some(model.to_owned()))
}

/// The keys whose values differ between `current` and `next`. Destructured
/// so a new setting fails to compile until it has a key.
pub(super) fn patch(current: &Settings, next: &Settings) -> Result<Patch, SettingsError> {
    let Settings {
        output_mode,
        delivery_mode,
        silence_duration,
        auto_stop,
        microphone,
        hold_microphone,
        mute_sound,
        return_sends,
        own_voice_only,
        cleanup_enabled,
        cleanup_fillers,
        cleanup_backtrack,
        cleanup_llm_enabled,
        cleanup_llm_model,
        vocabulary_enabled,
        vocabulary_dir,
        history_enabled,
        history_keep_audio,
        transcription_language,
        transcription_audio_retention,
        transcription_call_alerts,
        transcription_after_call,
        stats_enabled,
        assistant_id,
        assistant_models,
        memory_enabled,
        prompts,
        application_overrides,
        aria_key,
        ask_shortcut,
        prompt_list_shortcut,
        phone_submits,
        stt_language,
        tts_rate,
        provider_endpoint,
    } = next;
    let mut patch = Patch::new();
    if *output_mode != current.output_mode {
        patch.set_encoded(
            Key::DictationOutputMode,
            &OutputModeName::from(*output_mode),
        )?;
    }
    if *delivery_mode != current.delivery_mode {
        patch.set_encoded(
            Key::DictationDeliveryMode,
            &DeliveryModeName::from(*delivery_mode),
        )?;
    }
    if *silence_duration != current.silence_duration {
        patch.set(
            Key::DictationSilenceDurationMs,
            milliseconds(silence_duration.get()),
        );
    }
    if *auto_stop != current.auto_stop {
        let ms = auto_stop.map_or(0, |auto_stop| milliseconds(auto_stop.get()));
        patch.set(Key::DictationAutoStopMs, ms);
    }
    if *microphone != current.microphone {
        patch.set(Key::DictationMicrophone, microphone.as_str());
    }
    if *hold_microphone != current.hold_microphone {
        patch.set(Key::DictationHoldMicrophone, *hold_microphone);
    }
    if *mute_sound != current.mute_sound {
        patch.set(Key::DictationMuteSound, *mute_sound);
    }
    if *return_sends != current.return_sends {
        patch.set(Key::DictationReturnSends, *return_sends);
    }
    if *own_voice_only != current.own_voice_only {
        patch.set(Key::DictationOwnVoiceOnly, *own_voice_only);
    }
    if *cleanup_enabled != current.cleanup_enabled {
        patch.set(Key::DictationCleanupEnabled, *cleanup_enabled);
    }
    if *cleanup_fillers != current.cleanup_fillers {
        patch.set(Key::DictationCleanupFillers, *cleanup_fillers);
    }
    if *cleanup_backtrack != current.cleanup_backtrack {
        patch.set(Key::DictationCleanupBacktrack, *cleanup_backtrack);
    }
    if *cleanup_llm_enabled != current.cleanup_llm_enabled {
        patch.set(Key::DictationCleanupLlmEnabled, *cleanup_llm_enabled);
    }
    if *cleanup_llm_model != current.cleanup_llm_model {
        match cleanup_llm_model {
            Some(model) => patch.set(Key::DictationCleanupLlmModel, model.as_str()),
            None => patch.reset(Key::DictationCleanupLlmModel),
        };
    }
    if *vocabulary_enabled != current.vocabulary_enabled {
        patch.set(Key::DictationVocabularyEnabled, *vocabulary_enabled);
    }
    if *vocabulary_dir != current.vocabulary_dir {
        match vocabulary_dir {
            Some(directory) => patch.set(Key::DictationVocabularyDir, directory.as_str()),
            None => patch.reset(Key::DictationVocabularyDir),
        };
    }
    if *history_enabled != current.history_enabled {
        patch.set(Key::HistoryEnabled, *history_enabled);
    }
    if *history_keep_audio != current.history_keep_audio {
        patch.set(Key::HistoryKeepAudio, *history_keep_audio);
    }
    if *transcription_language != current.transcription_language {
        patch.set(
            Key::SystemTranscriptionLanguage,
            transcription_language.as_str(),
        );
    }
    if *transcription_audio_retention != current.transcription_audio_retention {
        patch.set_encoded(
            Key::SystemTranscriptionAudioRetention,
            &AudioRetentionName::from(*transcription_audio_retention),
        )?;
    }
    if *transcription_call_alerts != current.transcription_call_alerts {
        patch.set(
            Key::SystemTranscriptionCallAlerts,
            *transcription_call_alerts,
        );
    }
    if *transcription_after_call != current.transcription_after_call {
        patch.set(
            Key::SystemTranscriptionAfterCall,
            transcription_after_call.to_string(),
        );
    }
    if *stats_enabled != current.stats_enabled {
        match stats_enabled {
            Some(enabled) => patch.set(Key::StatsEnabled, *enabled),
            None => patch.reset(Key::StatsEnabled),
        };
    }
    if *assistant_id != current.assistant_id {
        match assistant_id {
            Some(id) => patch.set(Key::AssistantId, id.name()),
            None => patch.reset(Key::AssistantId),
        };
    }
    if *assistant_models != current.assistant_models {
        patch.set_entries(
            Key::AssistantModels,
            &models(&current.assistant_models),
            &models(assistant_models),
        )?;
    }
    if *memory_enabled != current.memory_enabled {
        patch.set(Key::MemoryEnabled, *memory_enabled);
    }
    if *prompts != current.prompts {
        patch.set_entries(
            Key::Prompts,
            &Keyed::from(&current.prompts),
            &Keyed::from(prompts),
        )?;
    }
    if *application_overrides != current.application_overrides {
        patch.set_entries(
            Key::ApplicationOverrides,
            &Keyed::from(&current.application_overrides),
            &Keyed::from(application_overrides),
        )?;
    }
    if *aria_key != current.aria_key {
        patch.set_encoded(Key::ShortcutsAriaKey, &AriaKeyName::from(*aria_key))?;
    }
    if *ask_shortcut != current.ask_shortcut {
        patch.set_encoded(Key::ShortcutsAsk, &ShortcutEntry::from(*ask_shortcut))?;
    }
    if *prompt_list_shortcut != current.prompt_list_shortcut {
        patch.set_encoded(
            Key::ShortcutsPromptList,
            &ShortcutEntry::from(*prompt_list_shortcut),
        )?;
    }
    if *phone_submits != current.phone_submits {
        patch.set(Key::PhoneSubmits, *phone_submits);
    }
    if *stt_language != current.stt_language {
        patch.set(Key::SttLanguage, stt_language.as_str());
    }
    if *tts_rate != current.tts_rate {
        patch.set(Key::TtsRate, rate_for_the_file(*tts_rate));
    }
    if *provider_endpoint != current.provider_endpoint {
        match provider_endpoint {
            Some(provider) => patch.set(Key::ProviderEndpoint, provider.endpoint()),
            None => patch.reset(Key::ProviderEndpoint),
        };
    }
    Ok(patch)
}

/// The rate holds a single-precision value, which would write 1.15 as
/// 1.149999976158142.
fn rate_for_the_file(rate: SpeakingRate) -> f64 {
    (f64::from(rate.get()) * RATE_STEPS_PER_UNIT).round() / RATE_STEPS_PER_UNIT
}

const RATE_STEPS_PER_UNIT: f64 = 100.0;

fn models(models: &BTreeMap<AssistantId, String>) -> Keyed<String> {
    models
        .iter()
        .map(|(id, model)| (id.name().to_owned(), model.clone()))
        .collect()
}

/// `auto_stop_ms = 0` turns auto-stop off.
const AUTO_STOP_OFF: u64 = 0;

fn milliseconds(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn assistant_id(name: &str, key: Key) -> Result<AssistantId, SettingsError> {
    name.parse().map_err(|_unknown| {
        invalid(
            key,
            InvalidValue::Unsupported {
                value: name.to_owned(),
                supported: AssistantId::ALL
                    .iter()
                    .map(|id| id.name())
                    .collect::<Vec<_>>()
                    .join(", "),
            },
        )
    })
}

fn shortcut(
    entry: Option<ShortcutEntry>,
    default: Option<super::Shortcut>,
    key: Key,
) -> Result<Option<super::Shortcut>, SettingsError> {
    match entry {
        Some(entry) => entry.shortcut().map_err(|source| invalid(key, source)),
        None => Ok(default),
    }
}

fn overrides(
    entries: &Keyed<super::ApplicationOverrideEntry>,
) -> Result<ApplicationOverrides, InvalidValue> {
    let entries = entries
        .iter()
        .map(|(id, entry)| {
            let id = ApplicationId::new(id).map_err(InvalidValue::Override)?;
            let entry = ApplicationOverride {
                excluded: entry.excluded,
                call_alerts: entry.call_alerts,
                overrides: DictationOverrides {
                    output_mode: entry.output_mode.map(Into::into),
                    delivery_mode: entry.delivery_mode.map(Into::into),
                },
            };
            Ok((id, entry))
        })
        .collect::<Result<Vec<_>, InvalidValue>>()?;
    ApplicationOverrides::new(entries).map_err(InvalidValue::Override)
}

fn prompt_list(entries: &Keyed<super::PromptEntry>) -> Result<Prompts, InvalidValue> {
    let prompts = entries
        .iter()
        .map(|(id, entry)| {
            let chord = entry.chord.map(|chord| chord.chord()).transpose()?;
            Prompt::new(
                PromptId::new(id).map_err(InvalidValue::Prompt)?,
                entry.name.clone(),
                entry.kind.into(),
                entry.file.clone(),
                entry.enabled,
                chord,
            )
            .map_err(InvalidValue::Prompt)
        })
        .collect::<Result<Vec<_>, InvalidValue>>()?;
    Prompts::new(prompts).map_err(InvalidValue::Prompt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Chord, Modifiers, Shortcut};
    use aria_platform::delivery::OutputMode;
    use aria_platform::hotkey::AriaKey;

    #[test]
    fn an_empty_file_reads_as_the_defaults() {
        assert_eq!(
            Settings::from_file(&SettingsFile::default()).expect("valid"),
            Settings::default()
        );
    }

    #[test]
    fn the_defaults_load_and_match_what_code_does_without_them() {
        let home = crate::testing::test_home();
        let defaults = crate::Loaded::parse(&crate::testing::defaults_text(), &home)
            .expect("every default is valid")
            .settings;

        let mut settings = crate::Settings::from_file(&defaults).expect("valid");
        assert_eq!(
            settings.assistant_id.take(),
            Some(crate::Settings::default().resolve_assistant_id())
        );
        assert_eq!(crate::Settings::default(), settings);
    }

    #[test]
    fn a_microphone_is_automatic_or_a_host_and_device() {
        let home = crate::testing::test_home();
        let file = |value: &str| format!("[dictation]\nmicrophone = \"{value}\"\n");
        for value in [
            "automatic",
            "system_default",
            "coreaudio:BuiltInMicrophoneDevice",
            "alsa:hw:0,0",
        ] {
            let loaded = crate::Loaded::parse(&file(value), &home).expect(value);
            assert_eq!(loaded.settings.microphone().as_str(), value);
        }
        for value in ["", "built-in", ":device", "coreaudio:"] {
            let error = crate::Loaded::parse(&file(value), &home).expect_err(value);
            assert!(
                matches!(
                    error,
                    SettingsError::Invalid {
                        key: Key::DictationMicrophone,
                        source: InvalidValue::Microphone(_),
                        ..
                    }
                ),
                "{value:?}: {error}"
            );
        }
    }

    #[test]
    fn every_setting_round_trips_through_its_key() {
        let defaults = Settings::default();
        let chord = Chord::new(
            15,
            Modifiers {
                control: true,
                ..Modifiers::default()
            },
        )
        .expect("a chord");
        let next = Settings {
            assistant_id: Some(AssistantId::Codex),
            assistant_models: [(AssistantId::Codex, "gpt-x".to_owned())].into(),
            history_enabled: false,
            history_keep_audio: true,
            transcription_language: "fr".parse().expect("a language"),
            transcription_audio_retention: crate::AudioRetention::WithTranscript,
            transcription_call_alerts: false,
            transcription_after_call: crate::AfterCall::Prompt(PromptId::new("reply").expect("id")),
            stats_enabled: Some(true),
            memory_enabled: true,
            cleanup_backtrack: false,
            cleanup_fillers: false,
            cleanup_llm_enabled: false,
            cleanup_llm_model: Some("qwen2.5:3b".to_owned()),
            provider_endpoint: Some(
                crate::LocalProvider::new("http://127.0.0.1:11434/v1/chat/completions")
                    .expect("valid"),
            ),
            cleanup_enabled: false,
            tts_rate: SpeakingRate::new(1.5).expect("valid"),
            mute_sound: false,
            return_sends: false,
            stt_language: "de".parse().expect("a language"),
            output_mode: if defaults.output_mode == OutputMode::Copy {
                OutputMode::Insert
            } else {
                OutputMode::Copy
            },
            delivery_mode: crate::DeliveryMode::Complete,
            silence_duration: SilenceDuration::new(Duration::from_millis(2000)).expect("valid"),
            auto_stop: None,
            microphone: "coreaudio:BuiltInMicrophoneDevice".parse().expect("an id"),
            hold_microphone: false,
            own_voice_only: true,
            aria_key: AriaKey::Fn,
            ask_shortcut: Some(Shortcut::Chord(chord)),
            prompt_list_shortcut: None,
            phone_submits: false,
            vocabulary_enabled: false,
            vocabulary_dir: Some(crate::Directory::new("/src/writ".into()).expect("valid")),
            application_overrides: ApplicationOverrides::new([(
                ApplicationId::new("com.tinyspeck.slackmacgap").expect("valid"),
                ApplicationOverride {
                    excluded: true,
                    call_alerts: Some(true),
                    overrides: DictationOverrides::default(),
                },
            )])
            .expect("valid"),
            prompts: Prompts::new(vec![
                Prompt::new(
                    PromptId::new("reply").expect("id"),
                    "Reply".to_owned(),
                    crate::PromptKind::Compose,
                    "/p/reply.md".into(),
                    true,
                    None,
                )
                .expect("prompt"),
            ])
            .expect("prompts"),
        };
        macro_rules! assert_every_field_differs {
            ($($field:ident),+ $(,)?) => {
                let Settings { $($field),+ } = &next;
                $(assert_ne!(*$field, defaults.$field, stringify!($field));)+
            };
        }
        assert_every_field_differs!(
            output_mode,
            delivery_mode,
            silence_duration,
            auto_stop,
            microphone,
            hold_microphone,
            mute_sound,
            return_sends,
            own_voice_only,
            cleanup_enabled,
            cleanup_fillers,
            cleanup_backtrack,
            cleanup_llm_enabled,
            cleanup_llm_model,
            vocabulary_enabled,
            vocabulary_dir,
            history_enabled,
            history_keep_audio,
            transcription_language,
            transcription_audio_retention,
            transcription_call_alerts,
            transcription_after_call,
            stats_enabled,
            assistant_id,
            assistant_models,
            memory_enabled,
            prompts,
            application_overrides,
            aria_key,
            ask_shortcut,
            prompt_list_shortcut,
            phone_submits,
            stt_language,
            tts_rate,
            provider_endpoint,
        );
        let patch = patch(&defaults, &next).expect("encodes");
        for key in patch.keys() {
            assert_eq!(key.apply(), crate::Apply::Live, "{key}");
        }
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("settings.toml");
        let written = crate::modify(&path, dir.path(), None, |_current| {
            Ok::<_, SettingsError>(patch.clone())
        })
        .expect("writes");
        let crate::Written::Applied(loaded) = written else {
            panic!("{written:?}");
        };

        assert_eq!(Settings::from_file(&loaded.settings).expect("valid"), next);
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.contains("[prompts.reply]"), "{text}");
        assert!(
            text.contains("[application_overrides.\"com.tinyspeck.slackmacgap\"]"),
            "{text}"
        );
        assert!(text.contains("auto_stop_ms = 0"), "{text}");
        assert!(text.contains("audio_retention = \"linked\""), "{text}");
        assert!(text.contains("after_call = \"prompt:reply\""), "{text}");
    }

    #[test]
    fn an_unchanged_setting_writes_nothing() {
        let current =
            Settings::from_file(&crate::testing::file("[dictation]\nmute_sound = true\n"))
                .expect("valid");
        assert!(patch(&current, &current).expect("encodes").is_empty());
    }
}
