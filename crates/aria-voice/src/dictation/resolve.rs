use super::{Cleanup, DictationRequest, DictationRoute, DictationSettings, TranscriptRoute};
use super::{ProjectChoice, ProjectLookup};
use crate::history::HistorySource;
use aria_platform::delivery::{Application, TargetPolicy};
use aria_settings::{ApplicationOverride, DeliveryMode, DictationOverrides, Settings};

impl DictationSettings {
    /// `application` is the app in front as dictation is admitted. Each
    /// setting comes from the request, else that app's overrides, else `settings`.
    pub fn resolve(
        settings: Settings,
        request: DictationRequest,
        application: Option<Application>,
    ) -> Self {
        let application_id = application
            .as_ref()
            .and_then(|application| application.bundle_id.clone());
        let application_overrides = application_id
            .as_deref()
            .and_then(|id| settings.application_overrides.get(id));
        // Exclusion of every app, not just this one, travels in `target`.
        let ApplicationOverride {
            excluded,
            overrides,
            call_alerts: _,
        } = application_overrides.unwrap_or_default();
        let is_overridden = excluded || overrides != DictationOverrides::default();
        let target = TargetPolicy {
            overridden_for: application_id.filter(|_| is_overridden),
            excluded: settings.application_overrides.excluded_ids(),
        };
        // Destructured so a new override field left unused here fails lint.
        let DictationOverrides {
            output_mode: application_output,
            delivery_mode: application_delivery,
        } = overrides;
        let route = TranscriptRoute::from(request.route);
        let requested = match request.route {
            DictationRoute::Deliver(requested) => requested,
            DictationRoute::TranscriptOnly | DictationRoute::HistoryOnly => {
                DictationOverrides::default()
            }
        };
        let output_mode = requested
            .output_mode
            .or(application_output)
            .unwrap_or(settings.output_mode);
        // A transcript that isn't typed has nowhere to stream to. Otherwise the
        // pipeline decides whether this can stream, since only it knows the engine.
        let delivery_mode = if route.delivers() {
            requested
                .delivery_mode
                .or(application_delivery)
                .unwrap_or(settings.delivery_mode)
        } else {
            DeliveryMode::Complete
        };
        let cleanup_target = settings.cleanup_target();
        Self {
            history_enabled: settings.history_enabled,
            history_keep_audio: settings.history_keep_audio,
            stats_enabled: settings.is_stats_enabled(),
            mute_sound: settings.mute_sound,
            return_sends: settings.return_sends,
            stt_language: settings.stt_language,
            output_mode,
            delivery_mode,
            stop_mode: request.stop_mode,
            inputs: request.inputs,
            silence_duration: settings.silence_duration,
            auto_stop: settings.auto_stop,
            own_voice_only: settings.own_voice_only,
            cleanup: Cleanup {
                enabled: settings.cleanup_enabled,
                fillers: settings.cleanup_fillers,
                backtrack: settings.cleanup_backtrack,
                llm: settings.cleanup_llm_enabled,
                target: cleanup_target,
            },
            route,
            project: if settings.vocabulary_enabled {
                match request.project {
                    ProjectChoice::Default => ProjectLookup::InFront {
                        fallback: settings.vocabulary_dir,
                    },
                    ProjectChoice::Folder(directory) => ProjectLookup::Folder(directory),
                    ProjectChoice::Off => ProjectLookup::Off,
                }
            } else {
                ProjectLookup::Off
            },
            application,
            source: HistorySource::Local,
            target,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::StopMode;
    use aria_platform::delivery::OutputMode;
    use aria_settings::DeliveryMode;
    use aria_settings::Directory;
    use aria_settings::{ApplicationId, ApplicationOverrides};

    const SLACK: &str = "com.tinyspeck.slackmacgap";

    fn front(bundle_id: &str) -> Option<Application> {
        Some(Application {
            name: "App".into(),
            bundle_id: Some(bundle_id.into()),
        })
    }

    fn with_slack(
        output_mode: OutputMode,
        delivery_mode: DeliveryMode,
        overrides: DictationOverrides,
    ) -> Settings {
        Settings {
            output_mode,
            delivery_mode,
            application_overrides: ApplicationOverrides::new([(
                ApplicationId::new(SLACK).expect("valid"),
                ApplicationOverride {
                    excluded: false,
                    call_alerts: Some(false),
                    overrides,
                },
            )])
            .expect("valid"),
            ..Settings::default()
        }
    }

    fn modes(settings: DictationSettings) -> (OutputMode, DeliveryMode) {
        (settings.output_mode, settings.delivery_mode)
    }

    #[test]
    fn the_front_apps_overrides_replace_settings() {
        let settings = with_slack(
            OutputMode::Insert,
            DeliveryMode::Streaming,
            DictationOverrides {
                output_mode: Some(OutputMode::InsertAndSubmit),
                delivery_mode: Some(DeliveryMode::Complete),
            },
        );
        let request = DictationRequest::new(StopMode::OnSilence);

        assert_eq!(
            modes(DictationSettings::resolve(
                settings.clone(),
                request.clone(),
                front(SLACK)
            )),
            (OutputMode::InsertAndSubmit, DeliveryMode::Complete)
        );
        assert_eq!(
            modes(DictationSettings::resolve(
                settings.clone(),
                request.clone(),
                front("com.apple.Notes")
            )),
            (OutputMode::Insert, DeliveryMode::Streaming)
        );
        assert_eq!(
            modes(DictationSettings::resolve(settings, request, None)),
            (OutputMode::Insert, DeliveryMode::Streaming)
        );
    }

    #[test]
    fn a_dictation_takes_the_inputs_its_request_allows() {
        let any = DictationRequest::new(StopMode::Manual);
        let local = DictationRequest {
            inputs: aria_kit::audio::Inputs::Local,
            ..DictationRequest::new(StopMode::OnSilence)
        };

        for request in [any, local] {
            let inputs = request.inputs;
            let settings = DictationSettings::resolve(Settings::default(), request, None);
            assert_eq!(settings.inputs, inputs);
        }
    }

    #[test]
    fn unset_overrides_inherit_and_requests_win() {
        let settings = with_slack(
            OutputMode::Insert,
            DeliveryMode::Streaming,
            DictationOverrides {
                output_mode: Some(OutputMode::InsertAndSubmit),
                delivery_mode: None,
            },
        );
        let request = DictationRequest {
            route: DictationRoute::Deliver(DictationOverrides {
                output_mode: Some(OutputMode::InsertOrCopy),
                delivery_mode: None,
            }),
            ..DictationRequest::new(StopMode::OnSilence)
        };

        assert_eq!(
            modes(DictationSettings::resolve(settings, request, front(SLACK))),
            (OutputMode::InsertOrCopy, DeliveryMode::Streaming)
        );
    }

    #[test]
    fn a_route_that_does_not_type_never_streams() {
        for route in [DictationRoute::TranscriptOnly, DictationRoute::HistoryOnly] {
            let request = DictationRequest {
                route,
                ..DictationRequest::new(StopMode::OnSilence)
            };

            let resolved = DictationSettings::resolve(
                with_slack(
                    OutputMode::Insert,
                    DeliveryMode::Streaming,
                    DictationOverrides::default(),
                ),
                request,
                None,
            );

            assert_eq!(resolved.delivery_mode, DeliveryMode::Complete);
            assert_eq!(resolved.route, TranscriptRoute::from(route));
        }
    }

    #[test]
    fn the_front_app_is_kept_for_history() {
        let settings = DictationSettings::resolve(
            Settings::default(),
            DictationRequest::new(StopMode::OnSilence),
            front(SLACK),
        );

        assert_eq!(settings.application, front(SLACK));
    }

    #[test]
    fn only_the_front_app_with_aria_off_is_excluded() {
        let mut settings = with_slack(
            OutputMode::Insert,
            DeliveryMode::Streaming,
            DictationOverrides::default(),
        );
        settings.application_overrides = ApplicationOverrides::new([(
            ApplicationId::new(SLACK).expect("valid"),
            ApplicationOverride {
                excluded: true,
                call_alerts: None,
                overrides: DictationOverrides::default(),
            },
        )])
        .expect("valid");
        let request = DictationRequest::new(StopMode::OnSilence);

        assert!(
            DictationSettings::resolve(settings.clone(), request.clone(), front(SLACK))
                .application_excluded()
        );
        assert!(
            !DictationSettings::resolve(settings, request, front("com.apple.Notes"))
                .application_excluded()
        );
    }

    #[test]
    fn delivery_is_pinned_only_to_an_app_with_overrides() {
        let settings = with_slack(
            OutputMode::Insert,
            DeliveryMode::Streaming,
            DictationOverrides {
                output_mode: Some(OutputMode::Copy),
                delivery_mode: None,
            },
        );
        let request = DictationRequest::new(StopMode::OnSilence);

        assert_eq!(
            DictationSettings::resolve(settings.clone(), request.clone(), front(SLACK))
                .target
                .overridden_for
                .as_deref(),
            Some(SLACK)
        );
        assert_eq!(
            DictationSettings::resolve(settings, request, front("com.apple.Notes"))
                .target
                .overridden_for,
            None
        );

        let only_quiet_calls = with_slack(
            OutputMode::Insert,
            DeliveryMode::Streaming,
            DictationOverrides::default(),
        );
        let request = DictationRequest::new(StopMode::OnSilence);
        assert_eq!(
            DictationSettings::resolve(only_quiet_calls, request, front(SLACK))
                .target
                .overridden_for,
            None,
            "a choice about calls says nothing about dictation"
        );
    }

    #[test]
    fn history_keep_audio_comes_from_the_settings() {
        for enabled in [true, false] {
            let settings = Settings {
                history_keep_audio: enabled,
                ..Settings::default()
            };
            let resolved = DictationSettings::resolve(
                settings,
                DictationRequest::new(StopMode::OnSilence),
                None,
            );
            assert_eq!(resolved.history_keep_audio, enabled);
        }
    }

    #[test]
    fn a_request_overrides_the_selected_vocabulary_only_while_vocabulary_is_on() {
        let selected = Directory::new("/projects/selected".into()).expect("absolute path");
        let explicit = Directory::new("/projects/explicit".into()).expect("absolute path");
        let settings = Settings {
            vocabulary_enabled: true,
            vocabulary_dir: Some(selected.clone()),
            ..Settings::default()
        };
        let project = |settings: &Settings, context| {
            DictationSettings::resolve(
                settings.clone(),
                DictationRequest {
                    project: context,
                    ..DictationRequest::new(StopMode::OnSilence)
                },
                None,
            )
            .project
        };

        assert_eq!(
            project(&settings, ProjectChoice::Default),
            ProjectLookup::InFront {
                fallback: Some(selected)
            }
        );
        assert_eq!(
            project(&settings, ProjectChoice::Folder(explicit.clone())),
            ProjectLookup::Folder(explicit.clone())
        );
        assert_eq!(project(&settings, ProjectChoice::Off), ProjectLookup::Off);
        let disabled = Settings {
            vocabulary_enabled: false,
            ..settings
        };
        assert_eq!(
            project(&disabled, ProjectChoice::Folder(explicit)),
            ProjectLookup::Off
        );
    }
}
