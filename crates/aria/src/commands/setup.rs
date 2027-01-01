use std::io::IsTerminal;

use crate::setup::stt_engine::ModelPolicy;
use crate::setup::{
    Enrolled, Grant, Options as SetupOptions, RestartReason, ServiceChange, SettingsWrite, TryOut,
};
use anyhow::Context;
use aria_settings::RunsOn;
use clap::Subcommand;

use super::service::service_status_message;

/// Aria.app's side of setup: `aria.setup.v1` protobuf frames on stdio,
/// never a terminal.
#[derive(Subcommand)]
pub(super) enum SetupCommand {
    /// Write one Inspection
    #[command(hide = true)]
    Inspect,
    /// Read one ApplyRequest, write ApplyResponses until the summary
    #[command(hide = true)]
    Apply,
    /// Read one SetSttEngineRequest, write responses until the summary
    #[command(hide = true)]
    SetSttEngine {
        #[arg(long)]
        installed_only: bool,
    },
    /// Read one SetSttRunsOnRequest, write responses until the summary
    #[command(hide = true)]
    SetSttRunsOn,
    /// Read one DownloadModelRequest, write responses until the summary
    #[command(hide = true)]
    DownloadModel,
}

pub(super) fn run(yes: bool, skip_models: bool) -> anyhow::Result<()> {
    let options = SetupOptions {
        yes,
        skip_models,
        interactive: std::io::stdin().is_terminal(),
        color: std::io::stdout().is_terminal(),
    };
    let summary = crate::setup::run(
        options,
        &mut std::io::stdin().lock(),
        &mut std::io::stdout(),
    )
    .context("setup did not finish")?;
    print_summary(&summary)?;
    Ok(())
}

pub(super) fn set_stt_engine(engine: &str) -> anyhow::Result<()> {
    let summary = crate::setup::stt_engine::set_stt_engine(
        engine,
        None,
        ModelPolicy::DownloadMissing {
            transfer_meter: std::io::stdout().is_terminal(),
        },
        &mut |_| Ok(()),
    )
    .context("setting the speech model did not finish")?;
    outln!()?;
    outln!("speech model {}", summary.engine)?;
    for (name, outcome) in &summary.models {
        outln!("{name:<12} {}", outcome.as_str())?;
    }
    outln!("settings     {}", settings_write_message(&summary.settings))?;
    Ok(())
}

pub(super) fn set_stt_runs_on(runs_on: RunsOn) -> anyhow::Result<()> {
    let summary = crate::setup::stt_runs_on::set_stt_runs_on(
        runs_on,
        std::io::stdout().is_terminal(),
        &mut |_| Ok(()),
    )
    .context("setting where speech recognition runs did not finish")?;
    outln!()?;
    outln!("recognition  {}", summary.runs_on.name())?;
    for (name, outcome) in &summary.models {
        outln!("{name:<12} {}", outcome.as_str())?;
    }
    outln!("settings     {}", settings_write_message(&summary.settings))?;
    Ok(())
}

fn print_summary(summary: &crate::setup::Summary) -> anyhow::Result<()> {
    let selections = &summary.selections;
    outln!()?;
    outln!("speech model {}", selections.stt)?;
    outln!("voice        {}", selections.tts)?;
    outln!("wake word    {}", on_off(selections.wake))?;
    outln!("settings     {}", settings_write_message(&summary.settings))?;
    match &summary.wakeword {
        Some(dir) => outln!("wake model   {}", dir.display())?,
        None => outln!("wake model   none shipped; set wake.model to your own")?,
    }
    for (name, outcome) in &summary.models {
        outln!("{name:<12} {}", outcome.as_str())?;
    }
    if let Some(unit) = &summary.legacy_agent {
        outln!("removed      {} (the Python wake agent)", unit.display())?;
    }
    outln!("service      {}", service_change_message(&summary.change))?;
    outln!("{}", service_status_message(&summary.service))?;
    if let Some(voice) = enrolled_message(&summary.enrolled) {
        outln!("voice        {voice}")?;
    }
    if let Some(press) = try_out_message(&summary.tried) {
        outln!("test press   {press}")?;
    }
    // The summary says only that a permission is missing. Doctor asks the
    // daemon which.
    if summary.grant == Grant::Waiting {
        outln!(
            "next         {}",
            crate::doctor::hotkey_unarmed_reason(None)
        )?;
    }
    if cfg!(target_os = "macos") {
        outln!("next         open Aria for the menu bar, then run `aria doctor`")?;
    } else {
        outln!("next         run `aria doctor`")?;
    }
    Ok(())
}

pub(super) fn run_for_app(command: SetupCommand) -> anyhow::Result<()> {
    anyhow::ensure!(
        !std::io::stdout().is_terminal(),
        "this writes protobuf for Aria.app; run `aria setup` instead"
    );
    let mut stdout = std::io::stdout().lock();
    match command {
        SetupCommand::Inspect => crate::setup::wire::inspect(&mut stdout),
        SetupCommand::Apply => crate::setup::wire::apply(&mut std::io::stdin().lock(), &mut stdout),
        SetupCommand::SetSttEngine { installed_only } => crate::setup::wire::set_stt_engine(
            &mut std::io::stdin().lock(),
            &mut stdout,
            installed_only,
        ),
        SetupCommand::SetSttRunsOn => {
            crate::setup::wire::set_stt_runs_on(&mut std::io::stdin().lock(), &mut stdout)
        }
        SetupCommand::DownloadModel => {
            crate::setup::wire::download_model(&mut std::io::stdin().lock(), &mut stdout)
        }
    }
    .context("setup did not finish")
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "on" } else { "off" }
}

fn service_change_message(change: &ServiceChange) -> String {
    let reasons = match change {
        ServiceChange::Kept => return "left running; nothing needs a restart".to_owned(),
        ServiceChange::Installed => return "installed".to_owned(),
        ServiceChange::Started => return "started".to_owned(),
        ServiceChange::Restarted(reasons) => reasons,
    };
    let reasons: Vec<String> = reasons
        .iter()
        .map(|reason| match reason {
            RestartReason::UnitChanged => "the service unit changed".to_owned(),
            RestartReason::ExecutableReplaced => {
                "the aria binary changed since it started".to_owned()
            }
            RestartReason::Settings(keys) => format!("settings {}", keys.join(", ")),
            RestartReason::NotAnswering => "the service wasn't answering".to_owned(),
        })
        .collect();
    format!("restarted: {}", reasons.join("; "))
}

fn settings_write_message(write: &SettingsWrite) -> String {
    match write {
        SettingsWrite::Unchanged => "unchanged".to_owned(),
        SettingsWrite::Written => "written".to_owned(),
    }
}

/// What to say about the voice, or nothing when there is nothing to report.
/// A run that never asked stays quiet: the reason is usually that no model
/// was fetched, and setup already printed that line.
fn enrolled_message(enrolled: &Enrolled) -> Option<String> {
    match enrolled {
        Enrolled::NotOffered => None,
        Enrolled::Declined => {
            Some("skipped; enroll later with `aria speaker enroll <name>`".into())
        }
        Enrolled::Done { name } => Some(format!("saved for {name}")),
        Enrolled::Failed(why) => Some(format!("not enrolled: {why}")),
    }
}

/// What the test press proved, or nothing when there was none.
fn try_out_message(tried: &TryOut) -> Option<String> {
    match tried {
        TryOut::NotOffered => None,
        TryOut::Declined => Some("skipped; try one with `aria dictate`".into()),
        TryOut::Done { heard, spoke } if *spoke => Some(format!("heard {heard:?}")),
        TryOut::Done { heard, .. } => Some(format!("heard {heard:?}, but the voice did not play")),
        TryOut::Failed(why) => Some(format!("did not work: {why}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Cli, Command};
    use clap::Parser;

    #[test]
    fn setup_takes_its_flags() {
        let parse = |arguments: &[&str]| {
            let cli = Cli::try_parse_from(arguments).expect("the setup command should parse");
            let Command::Setup {
                command: None,
                yes,
                skip_models,
                stt,
                server,
                local,
            } = cli.command
            else {
                panic!("a setup invocation should parse as Setup");
            };
            (yes, skip_models, stt, server, local)
        };

        assert_eq!(
            parse(&["aria", "setup"]),
            (false, false, None, false, false)
        );
        assert_eq!(
            parse(&["aria", "setup", "--yes", "--skip-models"]),
            (true, true, None, false, false)
        );
        assert_eq!(
            parse(&["aria", "setup", "--server"]),
            (false, false, None, true, false)
        );
        assert_eq!(
            parse(&["aria", "setup", "--local"]),
            (false, false, None, false, true)
        );
        assert!(Cli::try_parse_from(["aria", "setup", "--server", "--local"]).is_err());
        assert_eq!(
            parse(&["aria", "setup", "--stt", "moonshine"]),
            (false, false, Some("moonshine".to_owned()), false, false)
        );
        assert!(Cli::try_parse_from(["aria", "setup", "--stt", "moonshine", "--yes"]).is_err());
        assert!(Cli::try_parse_from(["aria", "setup", "--stt", "moonshine", "inspect"]).is_err());
        assert!(Cli::try_parse_from(["aria", "setup", "--stt", "moonshine", "--local"]).is_err());
    }

    #[test]
    fn setup_has_hidden_subcommands_for_the_app() {
        let cli = Cli::try_parse_from(["aria", "setup", "inspect"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup {
                command: Some(SetupCommand::Inspect),
                ..
            }
        ));
        let cli = Cli::try_parse_from(["aria", "setup", "apply"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup {
                command: Some(SetupCommand::Apply),
                ..
            }
        ));
        for installed in [false, true] {
            let mut args = vec!["aria", "setup", "set-stt-engine"];
            if installed {
                args.push("--installed-only");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Command::Setup {
                    command: Some(SetupCommand::SetSttEngine { installed_only }),
                    ..
                } if installed_only == installed
            ));
        }
        let cli = Cli::try_parse_from(["aria", "setup", "download-model"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Setup {
                command: Some(SetupCommand::DownloadModel),
                ..
            }
        ));
    }
}
