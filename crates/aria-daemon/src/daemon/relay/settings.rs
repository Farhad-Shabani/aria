//! The settings a paired phone may change: the ones a relayed recording
//! reads. Everything else is refused here, so pairing grants no Aria key, no
//! Mac-side audio control, and no folder path on this Mac. Prompt paths, the
//! vocabulary folder and per-app choices stay on the Mac in reads too.

use tonic::{Request, Response, Status};

use crate::ipc::wire;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{Key, Scope};

use super::super::service::{self, SettingsRpc};
use super::redacted;

pub(in crate::daemon) struct LanSettings {
    inner: SettingsRpc,
}

impl LanSettings {
    pub(in crate::daemon) fn new(inner: SettingsRpc) -> Self {
        Self { inner }
    }
}

#[tonic::async_trait]
impl wire::settings_service_server::SettingsService for LanSettings {
    async fn get(
        &self,
        mut request: Request<wire::GetSettingsRequest>,
    ) -> Result<Response<wire::SettingsSnapshot>, Status> {
        // The relay consumes the IDs locally. Phones use only the display name.
        request.get_mut().supported_assistant_ids = crate::ipc::protocol::assistant_ids();
        let mut response =
            wire::settings_service_server::SettingsService::get(&self.inner, request)
                .await
                .map_err(redacted)?;
        without_mac_choices(response.get_mut());
        Ok(response)
    }

    /// Only the settings reach a phone, never the restart keys a write
    /// left pending on the Mac.
    async fn update(
        &self,
        request: Request<wire::UpdateSettingsRequest>,
    ) -> Result<Response<wire::UpdateSettingsResponse>, Status> {
        let (metadata, extensions, mut update) = request.into_parts();
        update.supported_assistant_ids = crate::ipc::protocol::assistant_ids();
        if let Some(patch) = update.patch.take() {
            update.patch = Some(scoped(patch)?);
        }
        let mut response = wire::settings_service_server::SettingsService::update(
            &self.inner,
            Request::from_parts(metadata, extensions, update),
        )
        .await
        .map_err(redacted)?;
        let update = response.get_mut();
        update.restart_required.clear();
        match &mut update.result {
            Some(wire::update_settings_response::Result::Snapshot(snapshot)) => {
                without_mac_choices(snapshot);
            }
            Some(wire::update_settings_response::Result::Conflict(conflict)) => {
                if let Some(current) = &mut conflict.current {
                    without_mac_choices(current);
                }
            }
            None => {}
        }
        Ok(response)
    }

    /// Refused for phones. Only the Mac's shortcut recorder checks a patch
    /// before sending it, and a phone's update runs the same checks.
    async fn check(
        &self,
        _request: Request<wire::CheckSettingsRequest>,
    ) -> Result<Response<wire::CheckSettingsResponse>, Status> {
        Err(service::failed(
            "SettingsService/Check",
            RpcFailure::new(
                RpcErrorCode::PermissionDenied,
                "a patch is checked on the Mac",
            ),
        ))
    }

    /// The status names keys and quotes the file, which stay on the Mac.
    async fn get_status(
        &self,
        _request: Request<wire::GetSettingsStatusRequest>,
    ) -> Result<Response<wire::GetSettingsStatusResponse>, Status> {
        Err(service::failed(
            "SettingsService/GetStatus",
            RpcFailure::new(
                RpcErrorCode::PermissionDenied,
                "the settings status is read on the Mac",
            ),
        ))
    }
}

/// Strips Mac-only choices and identifying fields (paths, bundle IDs, device
/// IDs). Keeps `vocabulary_dir` present so the phone can offer to clear it.
/// Every proto field is named, so a new one fails to compile until it is kept
/// or stripped here.
fn without_mac_choices(snapshot: &mut wire::SettingsSnapshot) {
    let wire::SettingsSnapshot {
        revision: _,
        settings,
        streaming_unavailable: _,
        assistant_name: _,
        transcripts_dir,
        assistant_in_use,
    } = snapshot;
    transcripts_dir.clear();
    *assistant_in_use = wire::AssistantId::Unspecified as i32;
    if let Some(wire::Settings {
        output_mode: _,
        delivery_mode: _,
        silence_duration_ms: _,
        auto_stop_ms: _,
        hold_microphone: _,
        mute_sound: _,
        return_sends: _,
        cleanup_enabled: _,
        cleanup_fillers: _,
        cleanup_backtrack: _,
        cleanup_llm_enabled: _,
        own_voice_only: _,
        vocabulary_enabled: _,
        history_enabled: _,
        history_keep_audio: _,
        memory_enabled: _,
        aria_key: _,
        ask_shortcut: _,
        prompt_list_shortcut: _,
        phone_submits: _,
        stt_language: _,
        tts_rate: _,
        microphone,
        vocabulary_dir,
        stats_enabled,
        assistant_id,
        assistant_models,
        prompts,
        application_overrides,
        provider_endpoint,
        transcription_language,
        transcription_audio_retention,
        transcription_call_alerts,
        transcription_after_call,
    }) = settings
    {
        *assistant_id = None;
        assistant_models.clear();
        microphone.clear();
        if vocabulary_dir.is_some() {
            *vocabulary_dir = Some(String::new());
        }
        *stats_enabled = None;
        *prompts = Some(wire::Prompts::default());
        *application_overrides = Some(wire::ApplicationOverrides::default());
        *provider_endpoint = None;
        transcription_language.clear();
        *transcription_audio_retention = wire::AudioRetention::Unspecified as i32;
        *transcription_call_alerts = false;
        transcription_after_call.clear();
    }
}

/// Keeps the relay settings, which the key table scopes to the phone,
/// and refuses the rest. Every proto field is named, so a new one fails to
/// compile until it names the key it writes. Clearing the vocabulary folder
/// is allowed; choosing one from a phone is not.
pub(super) fn scoped(patch: wire::SettingsPatch) -> Result<wire::SettingsPatch, Status> {
    const METHOD: &str = "SettingsService/Update";
    let wire::SettingsPatch {
        output_mode,
        delivery_mode,
        silence_duration_ms,
        auto_stop_ms,
        microphone,
        hold_microphone,
        mute_sound,
        return_sends,
        cleanup_enabled,
        cleanup_fillers,
        cleanup_backtrack,
        cleanup_llm_enabled,
        own_voice_only,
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
    } = patch;
    let written = [
        (Key::DictationOutputMode, output_mode.is_some()),
        (Key::DictationDeliveryMode, delivery_mode.is_some()),
        (
            Key::DictationSilenceDurationMs,
            silence_duration_ms.is_some(),
        ),
        (Key::DictationAutoStopMs, auto_stop_ms.is_some()),
        (Key::DictationMicrophone, microphone.is_some()),
        (Key::DictationHoldMicrophone, hold_microphone.is_some()),
        (Key::DictationMuteSound, mute_sound.is_some()),
        (Key::DictationReturnSends, return_sends.is_some()),
        (Key::DictationCleanupEnabled, cleanup_enabled.is_some()),
        (Key::DictationCleanupFillers, cleanup_fillers.is_some()),
        (Key::DictationCleanupBacktrack, cleanup_backtrack.is_some()),
        (
            Key::DictationCleanupLlmEnabled,
            cleanup_llm_enabled.is_some(),
        ),
        (Key::DictationOwnVoiceOnly, own_voice_only.is_some()),
        (
            Key::DictationVocabularyEnabled,
            vocabulary_enabled.is_some(),
        ),
        (Key::DictationVocabularyDir, vocabulary_dir.is_some()),
        (Key::HistoryEnabled, history_enabled.is_some()),
        (Key::HistoryKeepAudio, history_keep_audio.is_some()),
        (
            Key::SystemTranscriptionLanguage,
            transcription_language.is_some(),
        ),
        (
            Key::SystemTranscriptionAudioRetention,
            transcription_audio_retention.is_some(),
        ),
        (
            Key::SystemTranscriptionCallAlerts,
            transcription_call_alerts.is_some(),
        ),
        (
            Key::SystemTranscriptionAfterCall,
            transcription_after_call.is_some(),
        ),
        (Key::StatsEnabled, stats_enabled.is_some()),
        (Key::AssistantId, assistant_id.is_some()),
        (Key::AssistantModels, !assistant_models.is_empty()),
        (Key::MemoryEnabled, memory_enabled.is_some()),
        (Key::Prompts, prompts.is_some()),
        (Key::ApplicationOverrides, application_overrides.is_some()),
        (Key::ShortcutsAriaKey, aria_key.is_some()),
        (Key::ShortcutsAsk, ask_shortcut.is_some()),
        (Key::ShortcutsPromptList, prompt_list_shortcut.is_some()),
        (Key::PhoneSubmits, phone_submits.is_some()),
        (Key::SttLanguage, stt_language.is_some()),
        (Key::TtsRate, tts_rate.is_some()),
        (Key::ProviderEndpoint, provider_endpoint.is_some()),
    ];
    if let Some((key, _)) = written
        .iter()
        .find(|(key, set)| *set && key.scope() != Scope::Phone)
    {
        return Err(service::failed(
            METHOD,
            RpcFailure::new(
                RpcErrorCode::PermissionDenied,
                format!("{key} is only changed on the Mac"),
            ),
        ));
    }
    if vocabulary_dir
        .as_deref()
        .is_some_and(|path| !path.is_empty())
    {
        return Err(service::failed(
            METHOD,
            RpcFailure::new(
                RpcErrorCode::PermissionDenied,
                "choose the vocabulary folder on the Mac; a phone can only clear it",
            ),
        ));
    }
    Ok(wire::SettingsPatch {
        stt_language,
        output_mode,
        delivery_mode,
        own_voice_only,
        vocabulary_enabled,
        vocabulary_dir,
        history_enabled,
        history_keep_audio,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;

    use super::super::super::settings::channel;
    use super::super::super::tasks::Supervised;
    use super::super::SETTINGS_NEED_FIXING;
    use super::*;
    use aria_settings::SettingsStatus;
    use aria_settings::SettingsStore;
    use wire::settings_service_server::SettingsService;

    struct RunningLan {
        lan: LanSettings,
        shutdown: CancellationToken,
        actor: tokio::task::JoinHandle<()>,
        _status: tokio::sync::watch::Sender<SettingsStatus>,
    }

    fn serve(store: Arc<SettingsStore>) -> RunningLan {
        let (handle, actor) = channel(store);
        let shutdown = CancellationToken::new();
        let actor = tokio::spawn(actor.run(shutdown.clone()));
        let (status, receiver) = tokio::sync::watch::channel(SettingsStatus::default());
        RunningLan {
            lan: LanSettings::new(SettingsRpc::new(handle, receiver)),
            shutdown,
            actor,
            _status: status,
        }
    }

    impl RunningLan {
        async fn stop(self) {
            self.shutdown.cancel();
            self.actor.await.unwrap();
        }
    }

    /// A fault in the file reaches the phone as a fixed sentence: nothing
    /// the file says, and no place in it.
    #[tokio::test]
    async fn a_phone_learns_only_that_the_mac_needs_fixing() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.toml");
        let store = Arc::new(SettingsStore::open(&path).unwrap());
        std::fs::write(&path, "[tts]\nrate = \"secret-value\"\n").unwrap();
        let running = serve(store);

        let refused = running
            .lan
            .update(Request::new(wire::UpdateSettingsRequest {
                expected_revision: 0,
                patch: Some(wire::SettingsPatch {
                    own_voice_only: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect_err("an invalid file is never written over");
        running.stop().await;

        let failure = crate::ipc::protocol::rpc_failure(&refused).expect("an Aria failure");
        assert_eq!(failure.code, RpcErrorCode::SettingsInvalid);
        assert_eq!(failure.message, SETTINGS_NEED_FIXING);
        assert_eq!(failure.settings_position, None);
        assert_eq!(refused.message(), SETTINGS_NEED_FIXING);
    }

    /// A read-only or locked file names its path on the Mac, and
    /// the home directory stays off the network.
    #[tokio::test]
    async fn no_lan_failure_holds_the_home_path() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let home_text = home.path().display().to_string();
        let path = home.path().join("settings.toml");
        std::fs::write(&path, "").unwrap();
        let store = Arc::new(SettingsStore::open(&path).unwrap());
        let revision = store.snapshot().unwrap().revision;
        let running = serve(store);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();

        let refused = running
            .lan
            .update(Request::new(wire::UpdateSettingsRequest {
                expected_revision: revision,
                patch: Some(wire::SettingsPatch {
                    history_enabled: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .expect_err("a read-only file refuses the write");
        running.stop().await;

        assert!(
            !refused.message().contains(&home_text),
            "{}",
            refused.message()
        );
        let failure = crate::ipc::protocol::rpc_failure(&refused).expect("an Aria failure");
        assert!(!failure.message.contains(&home_text), "{}", failure.message);
    }

    #[tokio::test]
    async fn a_phone_reads_the_settings_and_neither_checks_nor_reads_the_status() {
        let home = tempfile::tempdir().unwrap();
        let store = Arc::new(SettingsStore::open(home.path().join("settings.toml")).unwrap());
        let running = serve(store);

        let snapshot = running
            .lan
            .get(Request::new(wire::GetSettingsRequest::default()))
            .await
            .expect("the view is readable")
            .into_inner();
        let refused = running
            .lan
            .get_status(Request::new(wire::GetSettingsStatusRequest {}))
            .await
            .expect_err("the status stays on the Mac");
        let unchecked = running
            .lan
            .check(Request::new(wire::CheckSettingsRequest::default()))
            .await
            .expect_err("a check stays on the Mac");
        running.stop().await;

        assert!(snapshot.settings.is_some());
        assert_eq!(refused.code(), tonic::Code::PermissionDenied);
        assert_eq!(unchecked.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn older_clients_never_switch_assistants_or_lose_hidden_model_choices() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("settings.toml");
        std::fs::write(
            &path,
            "[assistant.models]\nantigravity = \"gemini-test\"\ncodex = \"visible\"\n",
        )
        .unwrap();
        let store = Arc::new(SettingsStore::open(path).unwrap());
        let running = serve(Arc::clone(&store));
        let desktop = &running.lan.inner;
        let get = || Request::new(wire::GetSettingsRequest::default());
        let before = desktop.get(get()).await.unwrap().into_inner();
        let initial = before.settings.unwrap();
        let visible = initial.assistant_models;
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].model_id, "visible");
        let edit = |revision, mute_sound| {
            Request::new(wire::UpdateSettingsRequest {
                expected_revision: revision,
                patch: Some(wire::SettingsPatch {
                    mute_sound: Some(mute_sound),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let updated = desktop
            .update(edit(before.revision, !initial.mute_sound))
            .await
            .unwrap()
            .into_inner();
        let Some(wire::update_settings_response::Result::Snapshot(after)) = updated.result else {
            panic!("expected update")
        };
        assert_eq!(after.settings.unwrap().assistant_models, visible);
        let stale = desktop
            .update(edit(before.revision, initial.mute_sound))
            .await
            .unwrap()
            .into_inner();
        let Some(wire::update_settings_response::Result::Conflict(conflict)) = stale.result else {
            panic!("expected conflict")
        };
        assert_eq!(
            conflict.current.unwrap().settings.unwrap().assistant_models,
            visible
        );

        let select = aria_settings::SettingsPatch {
            assistant_id: Some(aria_settings::config::AssistantId::Antigravity),
            ..Default::default()
        };
        let updated = desktop
            .update(Request::new((after.revision, select).into()))
            .await
            .unwrap()
            .into_inner();
        let Some(wire::update_settings_response::Result::Snapshot(active)) = updated.result else {
            panic!("expected update")
        };
        assert!(
            active
                .settings
                .unwrap()
                .assistant_models
                .iter()
                .any(|entry| entry.model_id == "gemini-test")
        );
        let write = edit(active.revision, initial.mute_sound);
        for error in [
            desktop.get(get()).await.unwrap_err(),
            desktop.update(write).await.unwrap_err(),
        ] {
            let failure = crate::ipc::protocol::rpc_failure(&error).unwrap();
            assert_eq!(failure.code, RpcErrorCode::Unsupported);
            assert!(failure.message.contains("Update Aria"));
        }
        assert_eq!(store.snapshot().unwrap().revision, active.revision);
        let phone = running.lan.get(get()).await.unwrap().into_inner();
        assert_eq!(phone.assistant_name, "Antigravity");
        let settings = phone.settings.unwrap();
        assert!(settings.assistant_id.is_none() && settings.assistant_models.is_empty());
        let change = wire::UpdateSettingsRequest {
            expected_revision: phone.revision,
            patch: Some(wire::SettingsPatch {
                history_enabled: Some(!settings.history_enabled),
                ..Default::default()
            }),
            ..Default::default()
        };
        let response = running
            .lan
            .update(Request::new(change))
            .await
            .unwrap()
            .into_inner();
        let Some(wire::update_settings_response::Result::Snapshot(changed)) = response.result
        else {
            panic!("expected phone update")
        };
        assert_eq!(changed.assistant_name, phone.assistant_name);
        assert_ne!(
            changed.settings.unwrap().history_enabled,
            settings.history_enabled
        );
        running.stop().await;
    }

    #[test]
    fn a_phone_snapshot_holds_no_paths_or_app_choices() {
        let mut snapshot = wire::SettingsSnapshot {
            revision: 1,
            streaming_unavailable: Vec::new(),
            assistant_name: String::new(),
            assistant_in_use: wire::AssistantId::ClaudeCode.into(),
            transcripts_dir: "/Users/you/.aria/transcripts".to_owned(),
            settings: Some(wire::Settings {
                assistant_id: Some(wire::AssistantId::Codex as i32),
                assistant_models: vec![wire::AssistantModelSetting {
                    assistant_id: wire::AssistantId::Codex as i32,
                    model_id: "gpt-5".to_owned(),
                }],
                prompts: Some(wire::Prompts {
                    entries: vec![wire::Prompt {
                        file: "/Users/you/reply.md".to_owned(),
                        ..Default::default()
                    }],
                }),
                application_overrides: Some(wire::ApplicationOverrides {
                    entries: vec![wire::ApplicationOverride {
                        application_id: "com.tinyspeck.slackmacgap".to_owned(),
                        excluded: true,
                        ..Default::default()
                    }],
                }),
                vocabulary_dir: Some("/Users/you/project".to_owned()),
                stats_enabled: Some(true),
                microphone: "coreaudio:00-11-22-33-44-55:input".to_owned(),
                phone_submits: true,
                provider_endpoint: Some("http://127.0.0.1:11434/v1/chat/completions".to_owned()),
                transcription_language: "fr".to_owned(),
                transcription_audio_retention: wire::AudioRetention::WithTranscript as i32,
                transcription_call_alerts: true,
                transcription_after_call: "none".to_owned(),
                ..Default::default()
            }),
        };

        without_mac_choices(&mut snapshot);

        assert_eq!(snapshot.transcripts_dir, "");
        assert_eq!(snapshot.assistant_in_use(), wire::AssistantId::Unspecified);
        let settings = snapshot.settings.unwrap();
        assert_eq!(settings.assistant_id, None);
        assert!(settings.assistant_models.is_empty());
        assert_eq!(settings.microphone, "");

        assert_eq!(settings.prompts, Some(wire::Prompts::default()));
        assert_eq!(settings.vocabulary_dir.as_deref(), Some(""));
        assert_eq!(settings.stats_enabled, None);
        assert_eq!(
            settings.application_overrides,
            Some(wire::ApplicationOverrides::default())
        );
        assert_eq!(settings.provider_endpoint, None);
        assert_eq!(settings.transcription_language, "");
        assert_eq!(
            settings.transcription_audio_retention,
            wire::AudioRetention::Unspecified as i32
        );
        assert!(!settings.transcription_call_alerts);
        assert_eq!(settings.transcription_after_call, "");
        assert!(
            settings.phone_submits,
            "the phone shows whether it may press Return"
        );
    }

    #[test]
    fn the_phone_settings_pass_unchanged() {
        let patch = wire::SettingsPatch {
            stt_language: Some("auto".to_owned()),
            output_mode: Some(wire::OutputMode::Insert as i32),
            delivery_mode: Some(wire::DeliveryMode::Complete as i32),
            own_voice_only: Some(true),
            vocabulary_enabled: Some(true),
            vocabulary_dir: Some(String::new()),
            history_enabled: Some(false),
            history_keep_audio: Some(true),
            ..Default::default()
        };
        assert_eq!(scoped(patch.clone()).unwrap(), patch);
    }

    #[test]
    fn copy_output_leaves_the_delivery_choice_alone() {
        let scoped = scoped(wire::SettingsPatch {
            output_mode: Some(wire::OutputMode::Copy as i32),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(scoped.delivery_mode, None);
    }

    #[test]
    fn mac_only_fields_are_refused() {
        let cases = [
            wire::SettingsPatch {
                stats_enabled: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                assistant_id: Some(wire::AssistantId::Codex as i32),
                ..Default::default()
            },
            wire::SettingsPatch {
                assistant_models: vec![wire::AssistantModelSetting {
                    assistant_id: wire::AssistantId::ClaudeCode as i32,
                    model_id: "opus".to_owned(),
                }],
                ..Default::default()
            },
            wire::SettingsPatch {
                assistant_models: vec![wire::AssistantModelSetting {
                    assistant_id: wire::AssistantId::Codex as i32,
                    model_id: String::new(),
                }],
                ..Default::default()
            },
            wire::SettingsPatch {
                silence_duration_ms: Some(500),
                ..Default::default()
            },
            wire::SettingsPatch {
                auto_stop_ms: Some(0),
                ..Default::default()
            },
            wire::SettingsPatch {
                microphone: Some("coreaudio:BuiltInMicrophoneDevice".to_owned()),
                ..Default::default()
            },
            wire::SettingsPatch {
                provider_endpoint: Some("http://127.0.0.1:8080/v1/chat/completions".to_owned()),
                ..Default::default()
            },
            wire::SettingsPatch {
                transcription_language: Some("fr".to_owned()),
                ..Default::default()
            },
            wire::SettingsPatch {
                transcription_audio_retention: Some(wire::AudioRetention::WithTranscript as i32),
                ..Default::default()
            },
            wire::SettingsPatch {
                transcription_call_alerts: Some(false),
                ..Default::default()
            },
            wire::SettingsPatch {
                transcription_after_call: Some("none".to_owned()),
                ..Default::default()
            },
            wire::SettingsPatch {
                aria_key: Some(wire::AriaKey::Fn as i32),
                ..Default::default()
            },
            wire::SettingsPatch {
                ask_shortcut: Some(wire::Shortcut::default()),
                ..Default::default()
            },
            wire::SettingsPatch {
                prompt_list_shortcut: Some(wire::Shortcut::default()),
                ..Default::default()
            },
            wire::SettingsPatch {
                prompts: Some(wire::Prompts::default()),
                ..Default::default()
            },
            wire::SettingsPatch {
                mute_sound: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                hold_microphone: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                return_sends: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                cleanup_fillers: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                cleanup_llm_enabled: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                application_overrides: Some(wire::ApplicationOverrides::default()),
                ..Default::default()
            },
            wire::SettingsPatch {
                memory_enabled: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                cleanup_backtrack: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                cleanup_enabled: Some(true),
                ..Default::default()
            },
            wire::SettingsPatch {
                tts_rate: Some(2.0),
                ..Default::default()
            },
            wire::SettingsPatch {
                vocabulary_dir: Some("/Users/someone/project".to_owned()),
                ..Default::default()
            },
            wire::SettingsPatch {
                phone_submits: Some(true),
                ..Default::default()
            },
        ];
        for patch in cases {
            let status = scoped(patch).expect_err("a Mac-only field must be refused");
            assert!(status.message().contains("Mac"), "{}", status.message());
            assert_eq!(status.code(), tonic::Code::PermissionDenied);
            assert_eq!(
                crate::ipc::protocol::rpc_failure(&status).unwrap().code,
                RpcErrorCode::PermissionDenied
            );
        }
    }
}
