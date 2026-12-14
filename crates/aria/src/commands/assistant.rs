use aria_daemon::{
    AssistantId, AssistantKind, AssistantReadiness, BrowserOpener, CheckedAssistant, ClientError,
    CommandLineApp, DaemonSession, SignInMethod, SignInProgress, TransportFailure,
};
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use clap::Subcommand;

use super::assistant_parser;
use super::runtime_paths;

#[derive(Subcommand)]
pub(super) enum AssistantCommand {
    /// List the models the installed assistant offers. Choose one with
    /// `aria settings set assistant.models.ASSISTANT MODEL_ID`
    Models {
        /// Which assistant's models; defaults to the selected assistant
        #[arg(long = "assistant", value_parser = assistant_parser(), value_name = "ASSISTANT")]
        assistant_id: Option<AssistantId>,
        /// Print the model list as JSON
        #[arg(long)]
        json: bool,
    },
    /// Check whether the assistant is ready, as Settings does. Exits 1 when
    /// it isn't
    Status {
        /// Which assistant to check; defaults to the selected assistant
        #[arg(long = "assistant", value_parser = assistant_parser(), value_name = "ASSISTANT")]
        assistant_id: Option<AssistantId>,
        /// Print the status as JSON
        #[arg(long)]
        json: bool,
    },
    /// Sign the assistant's command-line app in through the daemon, as
    /// Settings does
    SignIn {
        /// Which assistant to sign in; defaults to the selected assistant
        #[arg(long = "assistant", value_parser = assistant_parser(), value_name = "ASSISTANT")]
        assistant_id: Option<AssistantId>,
        /// Show a one-time code to enter on the sign-in page, for a browser
        /// on another computer. Only some assistants have one
        #[arg(long)]
        device_code: bool,
    },
}

pub(super) fn run(command: AssistantCommand) -> anyhow::Result<()> {
    match command {
        AssistantCommand::Models { assistant_id, json } => models(assistant_id, json),
        AssistantCommand::Status { assistant_id, json } => status(assistant_id, json),
        AssistantCommand::SignIn {
            assistant_id,
            device_code,
        } => sign_in(assistant_id, device_code),
    }
}

fn models(assistant_id: Option<AssistantId>, json: bool) -> anyhow::Result<()> {
    let session = DaemonSession::connect_at(&runtime_paths()?)?;
    let assistant_id = chosen(&session, assistant_id)?;
    let models = session.list_assistant_models(assistant_id)?;
    if json {
        println!("{}", serde_json::to_string(&models)?);
    } else {
        println!("Default");
        for model in models {
            println!("{}\t{}", model.id, model.name);
        }
    }
    Ok(())
}

fn status(assistant_id: Option<AssistantId>, json: bool) -> anyhow::Result<()> {
    let session = DaemonSession::connect_at(&runtime_paths()?)?;
    let selected = session.get_settings()?.settings.resolve_assistant_id();
    let assistant_id = assistant_id.unwrap_or(selected);
    let checked = session
        .check_assistant(assistant_id)
        .map_err(status_error)?;
    if json {
        let status = serde_json::json!({
            "assistant": assistant_id.name(),
            "status": readiness_name(checked.readiness),
            "fix": fix(&checked),
        });
        println!("{status}");
    } else {
        println!("{}", report(&checked));
        // Only the selected assistant has others to switch to.
        if assistant_id == selected && checked.readiness == AssistantReadiness::NotInstalled {
            match session.list_assistants() {
                Ok(assistants) => {
                    for other in others(&assistants, assistant_id) {
                        println!("{other}");
                    }
                }
                Err(error) => eprintln!(
                    "warning: Aria couldn't check the other assistants: {:#}",
                    anyhow::Error::from(error)
                ),
            }
        }
    }
    if checked.readiness != AssistantReadiness::Ready {
        std::process::exit(1);
    }
    Ok(())
}

/// The other assistants when the selected one isn't installed: how to switch
/// to each installed one, and the install page of each missing one.
fn others(assistants: &[CheckedAssistant], selected: AssistantId) -> Vec<String> {
    assistants
        .iter()
        .filter(|assistant| assistant.assistant_id != selected)
        .filter_map(|assistant| {
            let state = match assistant.readiness {
                AssistantReadiness::Ready => "is ready",
                AssistantReadiness::SignedOut => "is installed",
                AssistantReadiness::NotInstalled => return Some(report(assistant)),
                _ => return None,
            };
            Some(format!(
                "{} {state}; to use it, run `aria settings set assistant.id {}`",
                assistant.assistant_id.display_name(),
                assistant.assistant_id.name()
            ))
        })
        .collect()
}

fn app(assistant_id: AssistantId) -> Option<&'static CommandLineApp> {
    AssistantKind::of(assistant_id).command_line_app()
}

fn status_error(error: ClientError) -> anyhow::Error {
    if is_unimplemented(&error) {
        anyhow::anyhow!("this daemon can't check one assistant; update Aria and restart the daemon")
    } else {
        error.into()
    }
}

/// A daemon older than this `aria` doesn't know the call.
fn is_unimplemented(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Transport {
            kind: TransportFailure::Unimplemented,
            ..
        }
    )
}

fn sign_in(assistant_id: Option<AssistantId>, device_code: bool) -> anyhow::Result<()> {
    let session = DaemonSession::connect_at(&runtime_paths()?)?;
    let assistant_id = chosen(&session, assistant_id)?;
    let name = assistant_id.display_name();
    let method = if device_code {
        SignInMethod::DeviceCode
    } else {
        SignInMethod::Browser
    };
    // An app that opens its own browser hands over nothing to print.
    let opens_own_browser = app(assistant_id)
        .filter(|app| app.browser == BrowserOpener::App && method == SignInMethod::Browser);
    if let Some(app) = opens_own_browser {
        eprintln!(
            "signing in to {name}; finish in the browser it opens. If it asks for a code, press \
             Ctrl-C and run `{}` instead",
            app.terminal.command
        );
    }
    if app(assistant_id).is_some_and(|app| app.exclusive) {
        eprintln!("note: this stops any other {name} sign-in that is still open");
    }
    let checked = session
        .sign_in(assistant_id, method, |progress| show(name, progress))
        .map_err(|error| sign_in_error(assistant_id, method, error))?;
    println!("{}", signed_in(&checked, method)?);
    Ok(())
}

/// The line a finished sign-in prints, or why the assistant isn't signed in.
fn signed_in(checked: &CheckedAssistant, method: SignInMethod) -> anyhow::Result<String> {
    let name = checked.assistant_id.display_name();
    match checked.readiness {
        AssistantReadiness::Ready => Ok(format!("{name} is signed in")),
        AssistantReadiness::SignedOut => anyhow::bail!(
            "{name} still isn't signed in; {}",
            try_again(checked.assistant_id, method)
        ),
        _ => anyhow::bail!("{}", report(checked)),
    }
}

/// A device code is the other way in when a browser sign-in didn't work.
fn try_again(assistant_id: AssistantId, method: SignInMethod) -> String {
    let has_device_code = AssistantKind::of(assistant_id).signs_in_with(SignInMethod::DeviceCode);
    if method == SignInMethod::Browser && has_device_code {
        format!(
            "try again, or run `aria assistant sign-in --assistant {} --device-code`",
            assistant_id.name()
        )
    } else {
        "try again".to_owned()
    }
}

fn chosen(
    session: &DaemonSession,
    assistant_id: Option<AssistantId>,
) -> anyhow::Result<AssistantId> {
    Ok(match assistant_id {
        Some(assistant_id) => assistant_id,
        None => session.get_settings()?.settings.resolve_assistant_id(),
    })
}

/// Only the browser link is opened, and only on a Mac. The device-code page
/// is left for the user to open after reading the warning, as in Settings.
fn show(name: &str, progress: SignInProgress) {
    match progress {
        SignInProgress::Link(url) => {
            eprintln!("open this page to sign in to {name}, or press Ctrl-C to stop:\n  {url}");
            #[cfg(target_os = "macos")]
            if let Err(error) = open_in_browser(&url) {
                eprintln!("warning: the browser didn't open ({error:#}); open the page yourself");
            }
        }
        SignInProgress::DeviceCode {
            verification_url,
            user_code,
        } => {
            eprintln!(
                "This code signs {name} in on this computer. Enter it only if you started this \
                 sign-in. Never share it or enter someone else's code.\n  page  {verification_url}\n  \
                 code  {user_code}"
            );
        }
    }
}

/// `open` hands the page to the browser and returns at once.
#[cfg(target_os = "macos")]
fn open_in_browser(url: &str) -> anyhow::Result<()> {
    use crate::primitives::cancel::CancelToken;
    use crate::primitives::process::{self, Bounds, Capture};

    let bounds = Bounds {
        timeout: std::time::Duration::from_secs(10),
        stdout: Capture::KeepHead(0),
        stderr: Capture::KeepHead(0),
    };
    let mut command = std::process::Command::new("/usr/bin/open");
    command.arg(url);
    let output = process::run(&mut command, b"", bounds, &CancelToken::never())?;
    anyhow::ensure!(
        output.status.success(),
        "open exited with {}",
        output.status
    );
    Ok(())
}

/// What the daemon said, put in terms of what to run next.
fn sign_in_error(
    assistant_id: AssistantId,
    method: SignInMethod,
    error: ClientError,
) -> anyhow::Error {
    let name = assistant_id.display_name();
    let status = status_command(assistant_id);
    let or_terminal = |lead: &str| match terminal_sign_in(assistant_id) {
        Some(command) => format!("{lead}{command}"),
        None => String::new(),
    };
    let took_too_long = || {
        anyhow::anyhow!(
            "signing in to {name} took too long; check it with {status}, then try again"
        )
    };
    // The CLI may have saved its credentials before the answer was lost.
    let outcome_unknown = |error: ClientError| {
        anyhow::Error::from(error).context(format!(
            "Aria couldn't tell whether {name} signed in; check it with {status}"
        ))
    };
    let code = match &error {
        ClientError::Rpc(RpcFailure { code, .. }) => Some(*code),
        _ => None,
    };
    match (code, method) {
        // The daemon holds a cancelled sign-in until its CLI has stopped.
        (Some(RpcErrorCode::Busy), _) => anyhow::anyhow!(
            "another sign-in is running or still stopping; finish it or wait a moment, then try \
             again"
        ),
        (Some(RpcErrorCode::AssistantUnavailable), _) => anyhow::anyhow!(
            "{}",
            report(&CheckedAssistant {
                assistant_id,
                readiness: AssistantReadiness::NotInstalled,
                fix: None,
            })
        ),
        // An account that refuses codes is one cause among several.
        (
            Some(RpcErrorCode::Unsupported | RpcErrorCode::AssistantFailed),
            SignInMethod::DeviceCode,
        ) => match app(assistant_id).and_then(|app| app.permission) {
            Some(permission) => anyhow::anyhow!(
                "{name} couldn't sign in with a code; try again, or if your account refuses \
                 device codes, {permission}"
            ),
            None => anyhow::anyhow!("{name} couldn't sign in with a code; try again"),
        },
        (Some(RpcErrorCode::Unsupported), SignInMethod::Browser) => {
            anyhow::anyhow!("{name} can't sign in through Aria{}", or_terminal("; "))
        }
        (Some(RpcErrorCode::AssistantFailed), SignInMethod::Browser) => anyhow::anyhow!(
            "{name} didn't finish signing in; {}",
            try_again(assistant_id, method)
        ),
        (Some(RpcErrorCode::AssistantTimeout), _) => took_too_long(),
        (Some(RpcErrorCode::Internal), _) => outcome_unknown(error),
        (Some(_), _) => error.into(),
        (None, _) => match error {
            ClientError::Timeout(_) => took_too_long(),
            error if is_unimplemented(&error) => anyhow::anyhow!(
                "this daemon can't sign assistants in; update Aria and restart the daemon{}",
                or_terminal(", or ")
            ),
            error @ (ClientError::Transport { .. } | ClientError::MalformedResponse(_)) => {
                outcome_unknown(error)
            }
            error => error.into(),
        },
    }
}

/// Signing in without Aria, with the catch when the command has one.
fn terminal_sign_in(assistant_id: AssistantId) -> Option<String> {
    let terminal = &app(assistant_id)?.terminal;
    let command = terminal.command;
    Some(if terminal.replaces {
        format!(
            "run `{command}` in a terminal, which signs out the {} account you use now first",
            assistant_id.display_name()
        )
    } else {
        format!("run `{command}` in a terminal")
    })
}

/// The check that says what an assistant needs, whichever command found it
/// unready.
pub(super) fn status_command(assistant_id: AssistantId) -> String {
    format!(
        "`aria assistant status --assistant {}`",
        assistant_id.name()
    )
}

/// A signed-out assistant signs in through Aria, whichever command found it
/// signed out.
pub(super) fn signed_out(assistant_id: AssistantId) -> String {
    format!(
        "{} isn't signed in; {}",
        assistant_id.display_name(),
        sign_in_hint(assistant_id)
    )
}

fn sign_in_hint(assistant_id: AssistantId) -> String {
    format!(
        "run `aria assistant sign-in --assistant {}`",
        assistant_id.name()
    )
}

fn report(checked: &CheckedAssistant) -> String {
    let name = checked.assistant_id.display_name();
    let status = match checked.readiness {
        AssistantReadiness::SignedOut => return signed_out(checked.assistant_id),
        AssistantReadiness::Ready => format!("{name} is ready"),
        AssistantReadiness::NotInstalled => format!("{name} isn't installed"),
        AssistantReadiness::NotConfigured => format!("{name} isn't set up"),
        AssistantReadiness::Unreachable => format!("{name} isn't answering"),
        AssistantReadiness::ModelMissing => "the chosen model isn't available".to_owned(),
        AssistantReadiness::ModelUnset => format!("{name} has no model chosen"),
        AssistantReadiness::Unchecked => format!("Aria couldn't check {name}"),
    };
    match fix(checked) {
        Some(fix) => format!("{status}; {fix}"),
        None => status,
    }
}

/// What to do about the status. A signed-out assistant signs in through
/// Aria. A missing app adds the page that says how to install it, and an
/// unchecked one the status command that changes nothing.
fn fix(checked: &CheckedAssistant) -> Option<String> {
    let assistant_id = checked.assistant_id;
    let more = match checked.readiness {
        AssistantReadiness::SignedOut => return Some(sign_in_hint(assistant_id)),
        AssistantReadiness::NotInstalled => {
            app(assistant_id).map(|app| format!("see {}", app.install_url))
        }
        AssistantReadiness::Unchecked => app(assistant_id)
            .map(|app| format!("to check it yourself, run `{}`", app.status_command)),
        _ => None,
    };
    let steps: Vec<String> = checked.fix.iter().cloned().chain(more).collect();
    (!steps.is_empty()).then(|| steps.join("; "))
}

/// The status as `--json` prints it.
fn readiness_name(readiness: AssistantReadiness) -> &'static str {
    match readiness {
        AssistantReadiness::Ready => "ready",
        AssistantReadiness::NotInstalled => "not_installed",
        AssistantReadiness::SignedOut => "signed_out",
        AssistantReadiness::NotConfigured => "not_configured",
        AssistantReadiness::Unreachable => "unreachable",
        AssistantReadiness::ModelMissing => "model_missing",
        AssistantReadiness::ModelUnset => "model_unset",
        AssistantReadiness::Unchecked => "unchecked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{Cli, Command};
    use clap::Parser;

    #[test]
    fn assistant_models_lists_and_never_writes() {
        assert!(matches!(
            Cli::try_parse_from(["aria", "assistant", "models", "--json"])
                .unwrap()
                .command,
            Command::Assistant {
                command: AssistantCommand::Models { json: true, .. },
            }
        ));
        for args in [
            vec!["aria", "assistant", "model", "--list"],
            vec!["aria", "assistant", "models", "example"],
            vec!["aria", "assistant", "models", "--default"],
            vec!["aria", "assistant", "codex"],
            vec!["aria", "assistant"],
            vec!["aria", "model"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn status_and_sign_in_take_an_assistant_and_sign_in_a_code() {
        assert!(matches!(
            Cli::try_parse_from([
                "aria",
                "assistant",
                "status",
                "--assistant",
                "codex",
                "--json"
            ])
            .unwrap()
            .command,
            Command::Assistant {
                command: AssistantCommand::Status {
                    assistant_id: Some(AssistantId::Codex),
                    json: true,
                },
            }
        ));
        assert!(matches!(
            Cli::try_parse_from(["aria", "assistant", "sign-in", "--device-code"])
                .unwrap()
                .command,
            Command::Assistant {
                command: AssistantCommand::SignIn {
                    assistant_id: None,
                    device_code: true,
                },
            }
        ));
        for args in [
            vec!["aria", "assistant", "sign-in", "codex"],
            vec!["aria", "assistant", "sign-in", "--assistant", "openai"],
            vec!["aria", "assistant", "login"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?}");
        }
    }

    fn checked(
        assistant_id: AssistantId,
        readiness: AssistantReadiness,
        fix: Option<&str>,
    ) -> CheckedAssistant {
        CheckedAssistant {
            assistant_id,
            readiness,
            fix: fix.map(str::to_owned),
        }
    }

    #[test]
    fn a_signed_out_assistant_points_to_aria_sign_in_not_its_own_login() {
        let report = report(&checked(
            AssistantId::Codex,
            AssistantReadiness::SignedOut,
            Some("run `codex login` in Terminal"),
        ));

        assert_eq!(
            report,
            "Codex isn't signed in; run `aria assistant sign-in --assistant codex`"
        );
    }

    #[test]
    fn an_unchecked_cli_gives_the_reason_then_its_read_only_status_command() {
        let reason = "its status check couldn’t be read";

        assert_eq!(
            report(&checked(
                AssistantId::ClaudeCode,
                AssistantReadiness::Unchecked,
                Some(reason)
            )),
            format!(
                "Aria couldn't check Claude Code; {reason}; to check it yourself, run `claude auth status`"
            )
        );
        assert_eq!(
            report(&checked(
                AssistantId::LocalModel,
                AssistantReadiness::Unreachable,
                Some("start the server")
            )),
            "Local Provider isn't answering; start the server"
        );
        assert_eq!(
            report(&checked(
                AssistantId::Codex,
                AssistantReadiness::Ready,
                None
            )),
            "Codex is ready"
        );
    }

    #[test]
    fn a_missing_app_adds_the_page_that_says_how_to_install_it() {
        assert_eq!(
            report(&checked(
                AssistantId::ClaudeCode,
                AssistantReadiness::NotInstalled,
                Some("install the `claude` command")
            )),
            "Claude Code isn't installed; install the `claude` command; see \
             https://code.claude.com/docs/en/setup"
        );
    }

    #[test]
    fn the_other_assistants_are_marked_installed_or_missing() {
        let claude = checked(
            AssistantId::ClaudeCode,
            AssistantReadiness::NotInstalled,
            None,
        );
        let codex = |readiness| checked(AssistantId::Codex, readiness, None);
        let local = |readiness| checked(AssistantId::LocalModel, readiness, None);

        assert_eq!(
            others(
                &[
                    claude.clone(),
                    codex(AssistantReadiness::SignedOut),
                    local(AssistantReadiness::Ready)
                ],
                AssistantId::ClaudeCode
            ),
            [
                "Codex is installed; to use it, run `aria settings set assistant.id codex`",
                "Local Provider is ready; to use it, run `aria settings set assistant.id local-model`"
            ]
        );
        assert_eq!(
            others(
                &[
                    claude,
                    codex(AssistantReadiness::NotInstalled),
                    local(AssistantReadiness::NotConfigured)
                ],
                AssistantId::ClaudeCode
            ),
            ["Codex isn't installed; see https://learn.chatgpt.com/docs/codex/cli"]
        );
    }

    #[test]
    fn a_finished_sign_in_succeeds_only_when_the_assistant_is_ready() {
        let left = |assistant_id, readiness, fix, method| {
            signed_in(&checked(assistant_id, readiness, fix), method)
                .map_err(|error| error.to_string())
        };
        let codex = AssistantId::Codex;
        let browser = SignInMethod::Browser;

        assert_eq!(
            left(codex, AssistantReadiness::Ready, None, browser),
            Ok("Codex is signed in".to_owned())
        );
        assert_eq!(
            left(codex, AssistantReadiness::SignedOut, None, browser),
            Err(
                "Codex still isn't signed in; try again, or run `aria assistant sign-in \
                 --assistant codex --device-code`"
                    .to_owned()
            )
        );
        for (assistant_id, method) in [
            (codex, SignInMethod::DeviceCode),
            (AssistantId::ClaudeCode, browser),
        ] {
            let failure = left(assistant_id, AssistantReadiness::SignedOut, None, method)
                .expect_err("a signed-out assistant fails the command");
            assert!(
                failure.ends_with("still isn't signed in; try again"),
                "{failure}"
            );
        }
        assert_eq!(
            left(
                codex,
                AssistantReadiness::Unchecked,
                Some("its status check timed out"),
                browser
            ),
            Err(
                "Aria couldn't check Codex; its status check timed out; to check it yourself, \
                 run `codex login status`"
                    .to_owned()
            )
        );
    }

    fn refused(code: RpcErrorCode) -> ClientError {
        ClientError::Rpc(RpcFailure::new(code, "the daemon's message"))
    }

    fn unimplemented() -> ClientError {
        ClientError::Transport {
            kind: TransportFailure::Unimplemented,
            message: "unknown method".to_owned(),
        }
    }

    #[test]
    fn each_refusal_says_what_to_run_next() {
        let message =
            |assistant_id, method, error| sign_in_error(assistant_id, method, error).to_string();
        let codex = AssistantId::Codex;
        let browser = SignInMethod::Browser;

        assert!(message(codex, browser, refused(RpcErrorCode::Busy)).contains("still stopping"));
        assert!(
            message(codex, browser, refused(RpcErrorCode::Unsupported))
                .ends_with("which signs out the Codex account you use now first")
        );
        for code in [RpcErrorCode::Unsupported, RpcErrorCode::AssistantFailed] {
            assert!(
                message(codex, SignInMethod::DeviceCode, refused(code)).ends_with(
                    "try again, or if your account refuses device codes, turn on device code \
                     sign-in in your ChatGPT security settings, or ask your workspace \
                     administrator"
                )
            );
        }
        assert_eq!(
            message(codex, browser, refused(RpcErrorCode::AssistantUnavailable)),
            "Codex isn't installed; see https://learn.chatgpt.com/docs/codex/cli"
        );
        assert!(
            message(codex, browser, refused(RpcErrorCode::AssistantFailed))
                .ends_with("`aria assistant sign-in --assistant codex --device-code`")
        );
        assert_eq!(
            message(
                AssistantId::ClaudeCode,
                browser,
                refused(RpcErrorCode::AssistantFailed)
            ),
            "Claude Code didn't finish signing in; try again"
        );
        assert_eq!(
            message(codex, browser, refused(RpcErrorCode::InvalidRequest)),
            "the daemon's message"
        );
    }

    #[test]
    fn a_daemon_older_than_the_command_says_to_update_it() {
        let sign_in = |assistant_id| {
            sign_in_error(assistant_id, SignInMethod::Browser, unimplemented()).to_string()
        };

        assert!(
            sign_in(AssistantId::Codex).contains("restart the daemon, or run `codex login`"),
            "{}",
            sign_in(AssistantId::Codex)
        );
        assert_eq!(
            sign_in(AssistantId::LocalModel),
            "this daemon can't sign assistants in; update Aria and restart the daemon"
        );
        assert_eq!(
            status_error(unimplemented()).to_string(),
            "this daemon can't check one assistant; update Aria and restart the daemon"
        );
        assert_eq!(
            status_error(refused(RpcErrorCode::Unsupported)).to_string(),
            "the daemon's message"
        );
    }

    #[test]
    fn a_sign_in_whose_end_was_lost_points_to_the_status_check() {
        let message = |error| {
            format!(
                "{:#}",
                sign_in_error(AssistantId::Codex, SignInMethod::Browser, error)
            )
        };
        let status = "check it with `aria assistant status --assistant codex`";

        for timed_out in [
            refused(RpcErrorCode::AssistantTimeout),
            ClientError::Timeout(std::time::Duration::from_secs(660)),
        ] {
            assert_eq!(
                message(timed_out),
                format!("signing in to Codex took too long; {status}, then try again")
            );
        }
        for lost in [
            refused(RpcErrorCode::Internal),
            ClientError::MalformedResponse("the sign-in sent no result".to_owned()),
            ClientError::Transport {
                kind: TransportFailure::Unavailable,
                message: "the connection closed".to_owned(),
            },
        ] {
            let cause = lost.to_string();

            assert_eq!(
                message(lost),
                format!("Aria couldn't tell whether Codex signed in; {status}: {cause}")
            );
        }
    }
}
