use std::sync::Arc;

use aria_daemon::{
    DaemonSession, DeliveryMode, DictationOutcome, DictationRequest, DictationRoute, StopMode,
};

use aria_settings::DictationOverrides;

use super::CliOutputMode;
use super::logging::init_daemon_logging;
use super::runtime_paths;
use crate::cli::Interrupt;

pub(super) fn run(
    mode: Option<CliOutputMode>,
    toggle: bool,
    stream: bool,
    no_project: bool,
    history_only: bool,
) -> anyhow::Result<()> {
    let paths = runtime_paths()?;
    init_daemon_logging(paths.log_path())?;
    let session = Arc::new(DaemonSession::open_at(&paths)?);
    let project = if no_project || !session.get_settings()?.settings.vocabulary_enabled {
        aria_voice::dictation::ProjectChoice::Off
    } else {
        aria_voice::dictation::ProjectChoice::Folder(aria_settings::Directory::new(
            std::env::current_dir()?,
        )?)
    };
    let mut interrupt = Interrupt::install(&session)?;
    // Only `--stream` streams; the delivery setting never applies here.
    let delivery = if stream {
        DeliveryMode::Streaming
    } else {
        DeliveryMode::Complete
    };
    let mut recording = interrupt.recording();
    let outcome = session.request_dictation(
        DictationRequest {
            stop_mode: if toggle {
                StopMode::Manual
            } else {
                StopMode::OnSilence
            },
            route: if history_only {
                DictationRoute::HistoryOnly
            } else {
                DictationRoute::Deliver(DictationOverrides {
                    output_mode: mode.map(Into::into),
                    delivery_mode: Some(delivery),
                })
            },
            project,
            inputs: crate::audio::Inputs::Any,
        },
        |stage| recording.follow(stage),
    );
    if let Some(error) = recording.take_failure() {
        eprintln!("warning: the recording could not be stopped: {error:#}");
    }
    // There is one microphone. A second manual request ends the recording
    // already on it, so this run never listened to anything.
    match outcome? {
        DictationOutcome::StopAccepted => {
            recording.erase();
            eprintln!("stopped the recording already running");
        }
        DictationOutcome::Completed(result) => {
            recording.finish();
            if result.recording_issue.is_some() {
                eprintln!("warning: some speech may be missing");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use aria_daemon::OutputMode;
    use clap::Parser;

    use crate::commands::{Cli, Command};

    #[test]
    fn dictate_accepts_insert_and_submit() {
        let cli = Cli::try_parse_from(["aria", "dictate", "--mode", "insert-and-submit"]).unwrap();
        let Command::Dictate {
            mode: Some(mode), ..
        } = cli.command
        else {
            panic!("expected a dictation mode");
        };
        assert_eq!(OutputMode::from(mode), OutputMode::InsertAndSubmit);
    }

    #[test]
    fn dictate_saves_to_history_only_without_a_mode_or_streaming() {
        let cli = Cli::try_parse_from(["aria", "dictate", "--history-only", "--toggle"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Dictate {
                history_only: true,
                mode: None,
                ..
            }
        ));
        for conflicting in ["--stream", "--mode=copy"] {
            let arguments = ["aria", "dictate", "--history-only", conflicting];
            assert!(Cli::try_parse_from(arguments).is_err(), "{arguments:?}");
        }
    }
}
