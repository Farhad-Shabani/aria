use std::collections::BTreeMap;
use std::sync::Arc;

use aria_kit::synthesis::SpeakingRate;
use aria_kit::transcription::Language;
use tokio::sync::watch;

use super::{
    AfterCall, ApplicationId, ApplicationOverridesPatch, OverrideError, Prompts, Settings, Shortcut,
};
use super::{AudioRetention, DeliveryMode, Microphone, StreamingSupport};
use super::{InvalidValue, Key, Loaded, Patch, Refusal, Revision, SettingsCache, SettingsError};
use super::{StoreError, Written, view};
use crate::config::AssistantId;
use aria_kit::audio::{AutoStop, SilenceDuration};
use aria_platform::delivery::OutputMode;
use aria_platform::hotkey::AriaKey;

/// `revision` is the hash of the file's values, so a comment edit keeps it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingsSnapshot {
    pub revision: u64,
    pub settings: Settings,
    /// Derived from the engine the settings name; never written.
    pub streaming_unavailable: StreamingSupport,
    /// Where Aria keeps the transcripts history names:
    /// [`crate::TRANSCRIPTS_DIRECTORY`] under the home folder.
    pub transcripts_dir: std::path::PathBuf,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SettingsPatch {
    pub output_mode: Option<OutputMode>,
    pub delivery_mode: Option<DeliveryMode>,
    pub silence_duration: Option<SilenceDuration>,
    pub auto_stop: Option<Option<AutoStop>>,
    pub microphone: Option<Microphone>,
    pub hold_microphone: Option<bool>,
    pub mute_sound: Option<bool>,
    pub return_sends: Option<bool>,
    pub own_voice_only: Option<bool>,
    pub cleanup_enabled: Option<bool>,
    pub cleanup_fillers: Option<bool>,
    pub cleanup_backtrack: Option<bool>,
    pub cleanup_llm_enabled: Option<bool>,
    pub vocabulary_enabled: Option<bool>,
    pub vocabulary_dir: Option<Option<super::Directory>>,
    pub history_enabled: Option<bool>,
    pub history_keep_audio: Option<bool>,
    pub transcription_language: Option<Language>,
    pub transcription_audio_retention: Option<AudioRetention>,
    pub transcription_call_alerts: Option<bool>,
    pub transcription_after_call: Option<AfterCall>,
    pub stats_enabled: Option<bool>,
    pub assistant_id: Option<AssistantId>,
    pub assistant_models: BTreeMap<AssistantId, String>,
    pub memory_enabled: Option<bool>,
    pub prompts: Option<Prompts>,
    pub application_overrides: Option<ApplicationOverridesPatch>,
    pub aria_key: Option<AriaKey>,
    pub ask_shortcut: Option<Option<Shortcut>>,
    pub prompt_list_shortcut: Option<Option<Shortcut>>,
    pub phone_submits: Option<bool>,
    pub stt_language: Option<Language>,
    pub tts_rate: Option<SpeakingRate>,
    pub provider_endpoint: Option<Option<super::LocalProvider>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum UpdateResult {
    Updated {
        snapshot: SettingsSnapshot,
        /// Dotted keys that apply after a restart, the written ones or not.
        restart_required: Vec<String>,
    },
    Conflict(SettingsSnapshot),
}

/// The shared settings as a view over the settings file. Every write goes
/// through the settings write path; the watches belong to the settings cache.
pub struct SettingsStore {
    cache: Arc<SettingsCache>,
}

impl SettingsStore {
    pub fn new(cache: Arc<SettingsCache>) -> Self {
        Self { cache }
    }

    /// A store over its own settings file at `path`, for tests.
    #[cfg(any(test, feature = "test-util"))]
    pub fn open(path: impl Into<std::path::PathBuf>) -> Result<Self, StoreError> {
        let path = path.into();
        let home = path
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        Ok(Self::new(Arc::new(SettingsCache::open(path, home)?)))
    }

    pub fn aria_key(&self) -> watch::Receiver<AriaKey> {
        self.cache.aria_key()
    }

    pub fn call_note(&self) -> super::CallNoteSettings {
        self.cache.call_note()
    }

    pub fn snapshot(&self) -> Result<SettingsSnapshot, StoreError> {
        let loaded = self.cache.snapshot();
        self.snapshot_of(&loaded)
    }

    /// A client's patch against the revision it read.
    pub fn update(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
    ) -> Result<UpdateResult, StoreError> {
        self.write(Some(Revision::from(expected_revision)), |_current| {
            Ok(patch)
        })
    }

    /// The daemon's own write, made against the file as it stands.
    pub fn modify(&self, patch: SettingsPatch) -> Result<SettingsSnapshot, StoreError> {
        self.modify_with(|_current| Ok(patch))
    }

    /// A write with no revision, whose patch `edit` makes from the settings
    /// as the file holds them under the lock. An edit to one entry of a list
    /// then keeps every entry another writer changed since this store read
    /// it. An error from `edit` writes nothing.
    pub fn modify_with<E: From<StoreError>>(
        &self,
        edit: impl FnOnce(&Settings) -> Result<SettingsPatch, E>,
    ) -> Result<SettingsSnapshot, E> {
        match self.write(None, edit)? {
            UpdateResult::Updated { snapshot, .. } | UpdateResult::Conflict(snapshot) => {
                Ok(snapshot)
            }
        }
    }

    /// Tells whether an update would accept `patch`. Takes no lock and no
    /// revision, so the update can still conflict or find the file busy.
    pub fn check(&self, patch: SettingsPatch) -> Result<(), StoreError> {
        let current = self.cache.snapshot();
        let patch = Self::file_patch(patch, &Settings::from_file(&current.settings)?)?;
        match self.cache.check_patch(&patch)? {
            // `check_patch` takes no revision, so it never answers a conflict.
            // The match still has to name that arm.
            Written::Applied(_)
            | Written::AppliedRestartKey(_)
            | Written::Refused(Refusal::Conflict { .. }) => Ok(()),
            Written::Refused(Refusal::FileInvalid(error)) => Err(StoreError::FileInvalid(error)),
            Written::Refused(Refusal::Invalid(error)) => Err(StoreError::Settings(error)),
            Written::Refused(Refusal::ChangedRecently) => Err(StoreError::ChangedRecently),
        }
    }

    /// Changes no other line. Returns `false` and writes nothing when the file
    /// can't hold the choice: the ID isn't valid, or there is no room for
    /// another app.
    pub fn turn_off_call_alerts(&self, application_id: &str) -> Result<bool, StoreError> {
        if ApplicationId::new(application_id).is_err() {
            return Ok(false);
        }
        let mut patch = Patch::new();
        patch.set_below(
            Key::ApplicationOverrides,
            vec![application_id.to_owned(), "call_alerts".to_owned()],
            false.into(),
        );
        match self.cache.modify(None, |_| Ok::<_, SettingsError>(patch))? {
            // Without a revision there is no conflict.
            Written::Applied(_)
            | Written::AppliedRestartKey(_)
            | Written::Refused(Refusal::Conflict { .. }) => Ok(true),
            Written::Refused(Refusal::Invalid(SettingsError::Invalid {
                source: InvalidValue::Override(OverrideError::TooManyApplications),
                ..
            })) => Ok(false),
            Written::Refused(Refusal::FileInvalid(error)) => Err(StoreError::FileInvalid(error)),
            Written::Refused(Refusal::Invalid(error)) => Err(StoreError::Settings(error)),
            Written::Refused(Refusal::ChangedRecently) => Err(StoreError::ChangedRecently),
        }
    }

    fn write<E: From<StoreError>>(
        &self,
        expected: Option<Revision>,
        edit: impl FnOnce(&Settings) -> Result<SettingsPatch, E>,
    ) -> Result<UpdateResult, E> {
        let written = self
            .cache
            .modify(expected, |settings| -> Result<Patch, EditError<E>> {
                let current = Settings::from_file(settings)?;
                let patch = edit(&current).map_err(EditError::Edit)?;
                Self::file_patch(patch, &current).map_err(EditError::Store)
            })
            .map_err(EditError::into_inner)?;
        let updated = match written {
            Written::Applied(loaded) | Written::AppliedRestartKey(loaded) => {
                UpdateResult::Updated {
                    snapshot: self.snapshot_of(&loaded)?,
                    restart_required: self.cache.restart_required(),
                }
            }
            Written::Refused(Refusal::Conflict { current }) => {
                UpdateResult::Conflict(self.snapshot_of(&current)?)
            }
            Written::Refused(Refusal::FileInvalid(error)) => {
                return Err(StoreError::FileInvalid(error).into());
            }
            Written::Refused(Refusal::Invalid(error)) => {
                return Err(StoreError::Settings(error).into());
            }
            Written::Refused(Refusal::ChangedRecently) => {
                return Err(StoreError::ChangedRecently.into());
            }
        };
        Ok(updated)
    }
}

/// What the edit under the lock fails with: the caller's own refusal, or
/// the store's.
enum EditError<E> {
    Edit(E),
    Store(StoreError),
}

impl<E> From<SettingsError> for EditError<E> {
    fn from(error: SettingsError) -> Self {
        Self::Store(error.into())
    }
}

impl<E: From<StoreError>> EditError<E> {
    fn into_inner(self) -> E {
        match self {
            Self::Edit(error) => error,
            Self::Store(error) => error.into(),
        }
    }
}

impl SettingsStore {
    /// The keys of the settings file that `patch` changes. Fails if the result
    /// reuses a shortcut or names an invalid model.
    fn file_patch(patch: SettingsPatch, current: &Settings) -> Result<Patch, StoreError> {
        let next = patch.apply_to(current);
        next.validate_assistant_models()?;
        if next.shares_a_binding() {
            return Err(StoreError::BindingInUse);
        }
        Ok(view::patch(current, &next)?)
    }

    fn snapshot_of(&self, loaded: &Loaded) -> Result<SettingsSnapshot, StoreError> {
        Ok(SettingsSnapshot {
            revision: loaded.revision.get(),
            settings: Settings::from_file(&loaded.settings)?,
            streaming_unavailable: StreamingSupport::of(loaded.settings.choices()),
            transcripts_dir: self.cache.home().join(crate::TRANSCRIPTS_DIRECTORY),
        })
    }
}

impl SettingsPatch {
    fn apply_to(self, current: &Settings) -> Settings {
        let output_mode = self.output_mode.unwrap_or(current.output_mode);
        let delivery_mode = self.delivery_mode.unwrap_or(current.delivery_mode);
        let mut assistant_models = current.assistant_models.clone();
        assistant_models.extend(self.assistant_models);
        assistant_models.retain(|_, model_id| !model_id.is_empty());
        Settings {
            output_mode,
            delivery_mode,
            silence_duration: self.silence_duration.unwrap_or(current.silence_duration),
            auto_stop: self.auto_stop.unwrap_or(current.auto_stop),
            microphone: self
                .microphone
                .unwrap_or_else(|| current.microphone.clone()),
            hold_microphone: self.hold_microphone.unwrap_or(current.hold_microphone),
            mute_sound: self.mute_sound.unwrap_or(current.mute_sound),
            return_sends: self.return_sends.unwrap_or(current.return_sends),
            own_voice_only: self.own_voice_only.unwrap_or(current.own_voice_only),
            cleanup_enabled: self.cleanup_enabled.unwrap_or(current.cleanup_enabled),
            cleanup_fillers: self.cleanup_fillers.unwrap_or(current.cleanup_fillers),
            cleanup_backtrack: self.cleanup_backtrack.unwrap_or(current.cleanup_backtrack),
            cleanup_llm_enabled: self
                .cleanup_llm_enabled
                .unwrap_or(current.cleanup_llm_enabled),
            cleanup_llm_model: current.cleanup_llm_model.clone(),
            vocabulary_enabled: self
                .vocabulary_enabled
                .unwrap_or(current.vocabulary_enabled),
            vocabulary_dir: self
                .vocabulary_dir
                .unwrap_or_else(|| current.vocabulary_dir.clone()),
            history_enabled: self.history_enabled.unwrap_or(current.history_enabled),
            history_keep_audio: self
                .history_keep_audio
                .unwrap_or(current.history_keep_audio),
            transcription_language: self
                .transcription_language
                .unwrap_or_else(|| current.transcription_language.clone()),
            transcription_audio_retention: self
                .transcription_audio_retention
                .unwrap_or(current.transcription_audio_retention),
            transcription_call_alerts: self
                .transcription_call_alerts
                .unwrap_or(current.transcription_call_alerts),
            transcription_after_call: self
                .transcription_after_call
                .unwrap_or_else(|| current.transcription_after_call.clone()),
            stats_enabled: self.stats_enabled.or(current.stats_enabled),
            assistant_id: self.assistant_id.or(current.assistant_id),
            assistant_models,
            memory_enabled: self.memory_enabled.unwrap_or(current.memory_enabled),
            prompts: self.prompts.unwrap_or_else(|| current.prompts.clone()),
            application_overrides: match self.application_overrides {
                Some(patch) => patch
                    .apply_to(&current.application_overrides)
                    .without_inert(output_mode, delivery_mode),
                None => current.application_overrides.clone(),
            },
            aria_key: self.aria_key.unwrap_or(current.aria_key),
            ask_shortcut: self.ask_shortcut.unwrap_or(current.ask_shortcut),
            prompt_list_shortcut: self
                .prompt_list_shortcut
                .unwrap_or(current.prompt_list_shortcut),
            phone_submits: self.phone_submits.unwrap_or(current.phone_submits),
            stt_language: self
                .stt_language
                .unwrap_or_else(|| current.stt_language.clone()),
            tts_rate: self.tts_rate.unwrap_or(current.tts_rate),
            provider_endpoint: self
                .provider_endpoint
                .unwrap_or_else(|| current.provider_endpoint.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ApplicationOverrides, Chord, Modifiers, Prompt, PromptId};
    use super::*;
    use aria_platform::hotkey::Combo;

    fn revision(store: &SettingsStore) -> u64 {
        store.snapshot().expect("a snapshot").revision
    }

    fn new_store() -> (tempfile::TempDir, std::path::PathBuf, SettingsStore) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.toml");
        let store = SettingsStore::open(&path).unwrap();
        (home, path, store)
    }

    fn update(store: &SettingsStore, patch: SettingsPatch) {
        store.update(revision(store), patch).unwrap();
    }

    /// A toggle changes its own line and nothing else.
    #[test]
    fn an_unrelated_toggle_keeps_a_hand_written_override_line() {
        let written = "[dictation]\noutput_mode = \"insert\"\n\n\
            [application_overrides.\"com.app\"]\n\
            output_mode = \"insert\" # the same on purpose\n";
        let (_home, path, store) = store_with(written);

        update(
            &store,
            SettingsPatch {
                mute_sound: Some(true),
                ..Default::default()
            },
        );

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("output_mode = \"insert\" # the same on purpose"),
            "{text}"
        );
    }

    #[test]
    fn turning_off_call_alerts_changes_one_line_and_says_when_it_cant() {
        let zoom = "[application_overrides.\"us.zoom.xos\"]\noutput_mode = \"insert\" # mine\n";
        let written = format!("[dictation]\noutput_mode = \"insert\"\n\n{zoom}");
        let (_home, path, store) = store_with(&written);
        assert!(store.turn_off_call_alerts("us.zoom.xos").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("{written}call_alerts = false\n"));
        assert!(!store.turn_off_call_alerts("My Game").unwrap());

        let full: String = (0..64)
            .map(|app| format!("[application_overrides.\"app.{app}\"]\nexcluded = true\n"))
            .collect();
        let (_home, path, store) = store_with(&full);
        assert!(!store.turn_off_call_alerts("us.zoom.xos").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), full);
    }

    #[test]
    fn assistant_models_persist_independently_and_empty_resets_to_default() {
        let (_home, path, store) = new_store();
        let original = store.snapshot().unwrap();
        assert_eq!(original.settings.model_id(AssistantId::ClaudeCode), None);
        assert_eq!(original.settings.model_id(AssistantId::Codex), None);
        update(
            &store,
            SettingsPatch {
                assistant_models: [
                    (AssistantId::ClaudeCode, "claude-example".to_owned()),
                    (AssistantId::Codex, "codex-example".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
        );
        let reopened = SettingsStore::open(&path).unwrap();
        update(
            &reopened,
            SettingsPatch {
                assistant_id: Some(AssistantId::Codex),
                assistant_models: [(AssistantId::ClaudeCode, String::new())].into(),
                ..Default::default()
            },
        );
        let settings = SettingsStore::open(&path)
            .unwrap()
            .snapshot()
            .unwrap()
            .settings;
        assert_eq!(settings.model_id(AssistantId::ClaudeCode), None);
        assert_eq!(settings.model_id(AssistantId::Codex), Some("codex-example"));
        assert_eq!(settings.assistant_id, Some(AssistantId::Codex));
    }

    #[test]
    fn an_endpoint_is_set_and_cleared_but_stays_while_cleanup_uses_it() {
        let provider =
            super::super::LocalProvider::new("http://127.0.0.1:11434/v1/chat/completions").unwrap();
        let (_home, path, store) = new_store();
        let set = |endpoint| SettingsPatch {
            provider_endpoint: Some(endpoint),
            ..Default::default()
        };

        update(&store, set(Some(provider.clone())));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[provider]"), "{text}");
        update(&store, set(None));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("endpoint"), "{text}");

        update(&store, set(Some(provider.clone())));
        std::fs::write(
            &path,
            format!(
                "{}[dictation.cleanup.llm]\nmodel = \"qwen\"\n",
                std::fs::read_to_string(&path).unwrap()
            ),
        )
        .unwrap();
        let reopened = SettingsStore::open(&path).unwrap();
        assert!(reopened.update(revision(&reopened), set(None)).is_err());
        assert_eq!(
            reopened.snapshot().unwrap().settings.provider_endpoint,
            Some(provider)
        );
    }

    #[test]
    fn an_invalid_model_id_leaves_settings_unchanged() {
        let (_home, _path, store) = new_store();
        update(
            &store,
            SettingsPatch {
                mute_sound: Some(true),
                ..Default::default()
            },
        );
        let before = revision(&store);

        let refused = store.update(
            before,
            SettingsPatch {
                assistant_models: [(AssistantId::Codex, "two words".to_owned())].into(),
                ..Default::default()
            },
        );

        assert!(matches!(refused, Err(StoreError::InvalidModelId)));
        assert_eq!(revision(&store), before);
    }

    #[test]
    fn the_assistant_stays_unsaved_until_explicitly_selected() {
        let (_home, path, store) = new_store();
        assert_eq!(store.snapshot().unwrap().settings.assistant_id, None);
        update(
            &store,
            SettingsPatch {
                mute_sound: Some(false),
                ..Default::default()
            },
        );
        let reopened = SettingsStore::open(&path).unwrap();
        assert_eq!(reopened.snapshot().unwrap().settings.assistant_id, None);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[assistant]"), "{text}");

        update(
            &reopened,
            SettingsPatch {
                assistant_id: Some(AssistantId::Codex),
                ..Default::default()
            },
        );
        let reopened = SettingsStore::open(&path).unwrap();
        assert_eq!(
            reopened.snapshot().unwrap().settings.assistant_id,
            Some(AssistantId::Codex)
        );
        update(
            &reopened,
            SettingsPatch {
                mute_sound: Some(true),
                ..Default::default()
            },
        );
        assert_eq!(
            reopened.snapshot().unwrap().settings.assistant_id,
            Some(AssistantId::Codex)
        );
    }

    #[test]
    fn history_keep_audio_is_opt_in_and_snapshotted() {
        let (_home, path, store) = new_store();
        let original = store.snapshot().unwrap().settings;
        assert!(!original.history_keep_audio);

        for enabled in [true, false] {
            update(
                &store,
                SettingsPatch {
                    history_keep_audio: Some(enabled),
                    ..Default::default()
                },
            );
            let loaded = SettingsStore::open(&path)
                .unwrap()
                .snapshot()
                .unwrap()
                .settings;
            assert_eq!(loaded.history_keep_audio, enabled);
        }
    }

    #[test]
    fn stats_follow_history_until_they_are_set() {
        let (_home, path, store) = new_store();
        let is_on = || store.snapshot().unwrap().settings.is_stats_enabled();
        assert!(is_on());

        update(
            &store,
            SettingsPatch {
                history_enabled: Some(false),
                ..Default::default()
            },
        );
        assert!(!is_on());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[stats]"), "{text}");

        update(
            &store,
            SettingsPatch {
                history_enabled: Some(true),
                stats_enabled: Some(true),
                ..Default::default()
            },
        );
        update(
            &store,
            SettingsPatch {
                history_enabled: Some(false),
                ..Default::default()
            },
        );
        assert!(is_on());
    }

    #[test]
    fn vocabulary_selection_persists() {
        use crate::Directory;

        let (_home, path, store) = new_store();
        let selected = Directory::new("/projects/selected".into()).expect("absolute path");
        store
            .update(
                revision(&store),
                SettingsPatch {
                    vocabulary_enabled: Some(true),
                    vocabulary_dir: Some(Some(selected.clone())),
                    ..SettingsPatch::default()
                },
            )
            .expect("selection persists");
        let settings = SettingsStore::open(&path)
            .expect("reopen")
            .snapshot()
            .expect("snapshot")
            .settings;
        assert_eq!(settings.vocabulary_dir, Some(selected));
    }

    #[test]
    fn turning_vocabulary_off_keeps_its_folder_and_clearing_removes_it() {
        use crate::Directory;

        let selected = Directory::new("/projects/selected".into()).expect("absolute path");
        let settings = Settings {
            vocabulary_enabled: true,
            vocabulary_dir: Some(selected.clone()),
            ..Settings::default()
        };

        let disabled = SettingsPatch {
            vocabulary_enabled: Some(false),
            ..Default::default()
        }
        .apply_to(&settings);
        assert_eq!(disabled.vocabulary_dir, Some(selected));
        let cleared = SettingsPatch {
            vocabulary_dir: Some(None),
            ..Default::default()
        }
        .apply_to(&settings);
        assert!(cleared.vocabulary_dir.is_none());
    }

    #[test]
    fn an_app_value_matching_the_shared_one_is_dropped() {
        use super::super::{ApplicationId, ApplicationOverride, DictationOverrides};

        let slack = ApplicationId::new("com.tinyspeck.slackmacgap").expect("valid");
        let apps = ApplicationOverrides::new([(
            slack,
            ApplicationOverride {
                excluded: false,
                call_alerts: None,
                overrides: DictationOverrides {
                    output_mode: Some(OutputMode::Copy),
                    delivery_mode: Some(DeliveryMode::Complete),
                },
            },
        )])
        .expect("valid");
        let current = Settings {
            output_mode: OutputMode::Insert,
            delivery_mode: DeliveryMode::Streaming,
            application_overrides: apps.clone(),
            ..Settings::default()
        };

        let unnamed = SettingsPatch {
            output_mode: Some(OutputMode::Copy),
            ..Default::default()
        }
        .apply_to(&current);
        assert_eq!(unnamed.application_overrides, apps);

        let updated = SettingsPatch {
            output_mode: Some(OutputMode::Copy),
            application_overrides: Some(apps.into()),
            ..Default::default()
        }
        .apply_to(&current);

        assert_eq!(
            updated
                .application_overrides
                .get("com.tinyspeck.slackmacgap"),
            Some(ApplicationOverride {
                excluded: false,
                call_alerts: None,
                overrides: DictationOverrides {
                    output_mode: None,
                    delivery_mode: Some(DeliveryMode::Complete),
                },
            })
        );
    }

    #[test]
    fn one_binding_for_the_ask_and_the_prompt_list_is_refused() {
        let (_home, _path, store) = new_store();
        let control_option_a = Chord::new(
            0,
            Modifiers {
                control: true,
                option: true,
                ..Modifiers::default()
            },
        )
        .expect("a chord");

        for shared in [
            Shortcut::Chord(control_option_a),
            Shortcut::Combo(Combo::Shift),
        ] {
            let result = store.update(
                revision(&store),
                SettingsPatch {
                    ask_shortcut: Some(Some(shared)),
                    prompt_list_shortcut: Some(Some(shared)),
                    ..Default::default()
                },
            );
            assert!(
                matches!(result, Err(StoreError::BindingInUse)),
                "{shared:?}"
            );
        }
    }

    #[test]
    fn a_check_answers_like_an_update_and_leaves_the_file_as_it_was() {
        let (_home, path, store) = new_store();
        let control_option_a = Shortcut::Chord(
            Chord::new(
                0,
                Modifiers {
                    control: true,
                    option: true,
                    ..Modifiers::default()
                },
            )
            .expect("a chord"),
        );
        update(
            &store,
            SettingsPatch {
                ask_shortcut: Some(Some(control_option_a)),
                ..Default::default()
            },
        );
        let before = std::fs::read_to_string(&path).unwrap();

        let refused = store.check(SettingsPatch {
            prompt_list_shortcut: Some(Some(control_option_a)),
            ..Default::default()
        });
        let taken = store.check(SettingsPatch {
            mute_sound: Some(true),
            ..Default::default()
        });

        assert!(
            matches!(refused, Err(StoreError::BindingInUse)),
            "{refused:?}"
        );
        assert!(taken.is_ok(), "{taken:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    const PROMPTS: &str = "[prompts.reply]\n# keep me\nname = \"Reply\"\nkind = \"compose\"\nfile = \"~/p/reply.md\" # mine\n\n# the second\n[prompts.polish]\nname = \"Polish\"\nkind = \"rewrite\"\nfile = \"/p/polish.md\"\n";

    fn store_with(text: &str) -> (tempfile::TempDir, std::path::PathBuf, SettingsStore) {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.toml");
        std::fs::write(&path, text).unwrap();
        let store = SettingsStore::open(&path).unwrap();
        (home, path, store)
    }

    fn renamed(prompt: &Prompt, name: &str) -> Prompt {
        Prompt::new(
            PromptId::new(prompt.id().as_str()).unwrap(),
            name.to_owned(),
            prompt.kind(),
            prompt.file().to_path_buf(),
            prompt.enabled(),
            prompt.chord(),
        )
        .unwrap()
    }

    fn write_prompts(store: &SettingsStore, prompts: Vec<Prompt>) {
        store
            .modify(SettingsPatch {
                prompts: Some(Prompts::new(prompts).unwrap()),
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn a_prompt_edit_keeps_the_comments_inside_its_table() {
        let (_home, path, store) = store_with(PROMPTS);
        let current = store.snapshot().unwrap().settings.prompts;
        let [reply, polish] = current.entries() else {
            panic!("two prompts");
        };

        write_prompts(&store, vec![renamed(reply, "Answer"), polish.clone()]);

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            PROMPTS.replace("name = \"Reply\"", "name = \"Answer\"")
        );
    }

    #[test]
    fn removing_a_prompt_removes_only_its_table() {
        let (_home, path, store) = store_with(PROMPTS);
        let current = store.snapshot().unwrap().settings.prompts;

        write_prompts(&store, vec![current.entries()[0].clone()]);

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("[prompts.reply]\n# keep me\nname = \"Reply\""),
            "{text}"
        );
        assert!(
            !text.contains("polish") && !text.contains("the second"),
            "{text}"
        );
    }

    #[test]
    fn reordering_prompts_moves_each_table_with_its_comments() {
        let (_home, path, store) = store_with(PROMPTS);
        let current = store.snapshot().unwrap().settings.prompts;
        let [reply, polish] = current.entries() else {
            panic!("two prompts");
        };

        write_prompts(&store, vec![polish.clone(), reply.clone()]);

        let text = std::fs::read_to_string(&path).unwrap();
        let polish_at = text.find("[prompts.polish]").expect("polish stays");
        let reply_at = text.find("[prompts.reply]").expect("reply stays");
        assert!(polish_at < reply_at, "{text}");
        assert!(text.contains("# the second\n[prompts.polish]"), "{text}");
        assert!(text.contains("[prompts.reply]\n# keep me\n"), "{text}");
        let ids: Vec<String> = SettingsStore::open(&path)
            .unwrap()
            .snapshot()
            .unwrap()
            .settings
            .prompts
            .entries()
            .iter()
            .map(|prompt| prompt.id().as_str().to_owned())
            .collect();
        assert_eq!(ids, ["polish", "reply"]);
    }

    #[test]
    fn an_app_override_edit_keeps_its_other_lines() {
        let text = "[dictation]\noutput_mode = \"insert\"\n\n[application_overrides.\"com.tinyspeck.slackmacgap\"]\n# chats\noutput_mode = \"copy\"\nexcluded = false\n";
        let (_home, path, store) = store_with(text);
        let mut overrides: Vec<_> = store
            .snapshot()
            .unwrap()
            .settings
            .application_overrides
            .iter()
            .map(|(id, entry)| (id.clone(), *entry))
            .collect();
        overrides[0].1.excluded = true;

        store
            .modify(SettingsPatch {
                application_overrides: Some(ApplicationOverrides::new(overrides).unwrap().into()),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            text.replace("excluded = false", "excluded = true")
        );
    }
}
