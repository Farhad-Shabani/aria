use std::ffi::OsStr;
use std::path::Path;

use super::*;
use crate::chat::AnswerShape;
use crate::chat::cli_child::testing::{
    PATIENCE, detach_a_pipe_holder, fake_executable, stop_the_pipe_holder,
};

pub(super) const TEST_CLAUDE: Cli = Cli::Claude {
    home: PathBuf::new(),
    config: None,
};
pub(super) const TEST_CODEX: Cli = Cli::Codex {
    codex_home: PathBuf::new(),
    user_home: PathBuf::new(),
};
const TEST_AGY: Cli = Cli::Antigravity(PathBuf::new());

#[derive(Default)]
pub(super) struct Steps(pub(super) Vec<Step>);

impl StepSink for Steps {
    fn step(&mut self, step: Step) {
        self.0.push(step);
    }
}

#[test]
fn a_missing_skill_directory_is_empty_but_an_unreadable_one_fails_discovery() {
    for (id, root) in [
        (AssistantId::ClaudeCode, ".claude/skills"),
        (AssistantId::Antigravity, ".agents/skills"),
        (AssistantId::Codex, ".codex/skills"),
    ] {
        let home = tempfile::tempdir().unwrap();
        let assistant = CliAssistant::for_id(id, home.path(), &CliConfig::default()).unwrap();
        let workdir = || Ok::<_, AssistantError>(home.path().to_owned());
        let cancel = CancelToken::new();
        assert!(assistant.skill_names(workdir, &cancel).unwrap().is_empty());
        let path = home.path().join(root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "not a directory").unwrap();
        assert!(matches!(
            assistant.skill_names(workdir, &cancel),
            Err(AssistantError::Failed(_))
        ));
        cancel.cancel();
        assert!(matches!(
            assistant.skill_names(workdir, &cancel),
            Err(AssistantError::Cancelled)
        ));
    }
}

#[test]
fn each_command_line_app_names_the_status_command_its_check_runs() {
    for &id in AssistantId::ALL {
        let dir = Path::new("/test");
        let Some(assistant) = CliAssistant::for_id(id, dir, &CliConfig::default()) else {
            assert!(AssistantKind::of(id).command_line_app().is_none());
            continue;
        };
        let app = AssistantKind::of(id)
            .command_line_app()
            .expect("a CLI assistant has an app");

        assert_eq!(
            app.status_command,
            format!(
                "{} {}",
                assistant.binary.display(),
                assistant.cli.program().status_args.join(" ")
            )
        );
    }
}

/// Settings refuses the whole assistant list when one of these fails.
#[test]
fn every_command_line_app_passes_the_checks_settings_makes() {
    let plain = |text: &str, banned: &str| {
        !text
            .chars()
            .any(|character| character.is_control() || banned.contains(character))
    };
    for &assistant_id in aria_settings::config::AssistantId::ALL {
        assert!(plain(assistant_id.display_name(), "[]<>`"));
        let Some(app) = AssistantKind::of(assistant_id).command_line_app() else {
            continue;
        };
        assert!(app.install_url.starts_with("https://") && plain(app.install_url, " "));
        for command in [app.terminal.command, app.status_command] {
            assert!(command.len() <= 200 && plain(command, "`"), "{command}");
        }
        if let Some(permission) = app.permission {
            assert!(
                permission.len() <= 300 && plain(permission, "[]<>`"),
                "{permission}"
            );
        }
        assert_eq!(
            app.permission.is_some(),
            app.sign_in_methods.contains(&SignInMethod::DeviceCode)
        );
    }
}

#[test]
fn model_discovery_uses_each_assistants_configured_binary() {
    let directory = tempfile::tempdir().unwrap();
    let binary = directory.path().join("missing-assistant");
    let cancel = CancelToken::never();
    for assistant in AssistantId::ALL
        .iter()
        .filter_map(|&id| CliAssistant::for_id(id, directory.path(), &CliConfig::default()))
    {
        let result = assistant.with_binary(binary.clone()).models(&cancel);
        assert!(matches!(result, Err(AssistantError::Missing { binary: path }) if path == binary));
    }
}

fn status_cli(directory: &Path, cli: &Cli, body: &str) -> PathBuf {
    let name = format!("status-{}", directory.read_dir().unwrap().count());
    let args = cli.program().status_args.join(" ");
    fake_executable(
        directory,
        &name,
        &format!("[ \"$*\" = '{args}' ] || exit 9\n{body}"),
    )
}

#[test]
fn only_the_exact_signed_out_answer_is_a_sign_out() {
    const SIGNED_OUT: &str =
        r#"{"loggedIn": false, "authMethod": "none", "apiProvider": "firstParty"}"#;
    let directory = tempfile::tempdir().unwrap();
    let never = CancelToken::never();
    let claude_says = |stdout: &str, stderr: &str, code: i32| {
        format!("printf '%s' '{stdout}'; printf '%s' '{stderr}' >&2; exit {code}")
    };
    let cases = [
        (TEST_CLAUDE, claude_says("secret", "secret", 0), "ready"),
        (
            TEST_CLAUDE,
            claude_says(&format!("\n{SIGNED_OUT}\n\n"), "\n", 1),
            "signed out",
        ),
        (
            TEST_CLAUDE,
            r#"printf '{"loggedIn":false,"authMethod":"none","apiProvider":"\377"}'; exit 1"#
                .to_owned(),
            "unchecked",
        ),
        (
            TEST_CLAUDE,
            claude_says(r#"{"loggedIn":true,"authMethod":"none"}"#, "", 1),
            "unchecked",
        ),
        (
            TEST_CLAUDE,
            claude_says(r#"{"loggedIn":false,"authMethod":"secret"}"#, "", 1),
            "unchecked",
        ),
        (
            TEST_CLAUDE,
            claude_says(
                r#"{"loggedIn":false,"loggedIn":true,"authMethod":"none"}"#,
                "",
                1,
            ),
            "unchecked",
        ),
        (
            TEST_CLAUDE,
            claude_says(r#"[false,"none"]"#, "", 1),
            "unchecked",
        ),
        (
            TEST_CLAUDE,
            claude_says(SIGNED_OUT, "secret: keychain unreadable", 1),
            "unchecked",
        ),
        (TEST_CLAUDE, claude_says(SIGNED_OUT, "", 2), "unchecked"),
        (
            TEST_CODEX,
            "echo 'Not logged in' >&2; exit 1".to_owned(),
            "signed out",
        ),
        (
            TEST_CODEX,
            "echo secret; echo 'Not logged in' >&2; exit 1".to_owned(),
            "unchecked",
        ),
        (
            TEST_CODEX,
            "echo 'Not logged in.' >&2; exit 1".to_owned(),
            "unchecked",
        ),
        (
            Cli::Antigravity(directory.path().into()),
            "echo \"Error: not signed in; run 'antigravity login' to sign in\" >&2; exit 1"
                .to_owned(),
            "signed out",
        ),
        (
            Cli::Antigravity(directory.path().into()),
            "echo secret >&2; exit 1".to_owned(),
            "unchecked",
        ),
    ];
    for (cli, body, expected) in cases {
        let status = cli.check_ready(&status_cli(directory.path(), &cli, &body), &never);

        let found = match &status {
            AssistantStatus::Ready => "ready",
            AssistantStatus::SignedOut { fix } => {
                assert_eq!(*fix, cli.program().sign_in_fix);
                "signed out"
            }
            AssistantStatus::Unchecked(AssistantError::Failed(_)) => "unchecked",
            other => panic!("{cli:?} `{body}`: {other:?}"),
        };
        assert_eq!(found, expected, "{cli:?} `{body}`");
        let fix = status.fix().unwrap_or_default();
        assert!(!fix.contains("secret"), "{cli:?} `{body}`: {fix}");
    }
}

#[test]
fn a_status_check_that_cannot_finish_is_unchecked_or_not_installed() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing");
    let slow = status_cli(directory.path(), &TEST_CODEX, "sleep 30");
    let flooding = status_cli(directory.path(), &TEST_CODEX, "yes secret");
    let never = CancelToken::never();
    let cancelled = CancelToken::new();
    cancelled.cancel();

    assert!(matches!(
        TEST_CLAUDE.check_ready(&missing, &never),
        AssistantStatus::NotInstalled { binary } if binary == missing
    ));
    assert!(matches!(
        TEST_CODEX.check_ready(&slow, &cancelled),
        AssistantStatus::Unchecked(AssistantError::Cancelled)
    ));
    assert!(matches!(
        TEST_CODEX.check_ready_within(&slow, Duration::from_millis(200), &never),
        AssistantStatus::Unchecked(AssistantError::Timeout(_))
    ));
    let flooded = TEST_CODEX.check_ready(&flooding, &never);
    assert!(
        matches!(&flooded, AssistantStatus::Unchecked(AssistantError::Failed(message)) if !message.contains("secret")),
        "{flooded:?}"
    );
}

#[test]
fn a_status_with_either_pipe_still_open_is_unchecked_without_waiting() {
    for (redirect, code) in [("1", 1), ("2", 1), ("1", 0)] {
        let directory = tempfile::tempdir().unwrap();
        let body = format!(
            "echo 'Not logged in' >&2\nexec {redirect}>/dev/null\n{}\nexit {code}",
            detach_a_pipe_holder(directory.path())
        );
        let codex = status_cli(directory.path(), &TEST_CODEX, &body);
        let started = Instant::now();

        let status = TEST_CODEX.check_ready(&codex, &CancelToken::never());

        stop_the_pipe_holder(directory.path());
        assert!(
            matches!(
                status,
                AssistantStatus::Unchecked(AssistantError::Failed(_))
            ),
            "{body}: {status:?}"
        );
        assert!(started.elapsed() < READY_CHECK_TIMEOUT);
    }
}

#[test]
fn a_status_check_runs_in_a_directory_of_its_own_that_is_gone_after() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("cwd");
    let codex = status_cli(
        directory.path(),
        &TEST_CODEX,
        &format!("pwd > '{}'", log.display()),
    );

    let status = TEST_CODEX.check_ready(&codex, &CancelToken::never());

    assert!(matches!(status, AssistantStatus::Ready), "{status:?}");
    let cwd = std::fs::read_to_string(&log).unwrap();
    let cwd = Path::new(cwd.trim());
    assert_ne!(cwd, std::env::current_dir().unwrap());
    assert!(
        cwd.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("aria-status-")),
        "{}",
        cwd.display()
    );
    assert!(!cwd.exists());
}

#[test]
fn claude_signs_in_with_only_the_environment_it_needs() {
    let directory = tempfile::tempdir().unwrap();
    let log = directory.path().join("env");
    let claude = fake_executable(
        directory.path(),
        "claude",
        &format!("env > '{}'", log.display()),
    );
    let path = std::env::var_os("PATH").unwrap_or_default();
    let environment = [
        ("PATH", path.as_os_str()),
        ("HOME", OsStr::new("/home/aria")),
        ("ANTHROPIC_API_KEY", OsStr::new("kept")),
        ("ARIA_TEST_UNRELATED_SECRET", OsStr::new("secret")),
        ("CLAUDECODE", OsStr::new("1")),
    ]
    .map(|(name, value)| (OsString::from(name), value.to_owned()));
    let command = claude::PROGRAM.command_with(&claude, environment);

    sign_in::browser::sign_in(
        command,
        &["auth", "login"],
        SignInMethod::Browser,
        PATIENCE,
        &CancelToken::never(),
    )
    .expect("the sign-in succeeds");

    let env = std::fs::read_to_string(&log).unwrap();
    let names: Vec<&str> = env
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();
    for kept in ["PATH", "HOME", "ANTHROPIC_API_KEY"] {
        assert!(names.contains(&kept), "{kept}: {names:?}");
    }
    for dropped in ["ARIA_TEST_UNRELATED_SECRET", "CLAUDECODE"] {
        assert!(!names.contains(&dropped), "{dropped}: {names:?}");
    }
}

#[test]
fn browser_sign_in_offers_no_links_or_codes() {
    let directory = tempfile::tempdir().unwrap();
    for (cli, name, args) in [
        (TEST_CLAUDE, "claude", "auth login"),
        (Cli::Antigravity(directory.path().into()), "agy", "login"),
    ] {
        let binary = fake_executable(
            directory.path(),
            name,
            &format!(
                "[ \"$*\" = '{args}' ] || exit 9\necho https://example.com/authorize?code=true"
            ),
        );
        let mut offered = 0;

        let signed_in = CliAssistant {
            binary: binary.into(),
            cli,
        }
        .sign_in(SignInMethod::Browser, &CancelToken::never(), &mut |_| {
            offered += 1;
        });

        assert!(signed_in.is_ok(), "{signed_in:?}");
        assert_eq!(offered, 0);
    }
}

pub(super) fn argv(command: &Command) -> Vec<String> {
    command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn each_cli_gets_only_what_it_needs_from_the_environment() {
    let receives = |cli: Cli, name: &str| {
        let env = [(OsString::from(name), OsString::from("value"))];
        let command = cli
            .program()
            .command_with(Path::new(cli.program().binary), env);
        command
            .get_envs()
            .any(|(key, value)| key == name && value.is_some())
    };
    for name in ["PATH", "HOME", "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR"] {
        assert!(receives(TEST_CLAUDE, name), "{name}");
    }
    for name in ["PATH", "HOME", "OPENAI_API_KEY", "CODEX_HOME"] {
        assert!(receives(TEST_CODEX, name), "{name}");
    }
    for name in [
        "GITHUB_TOKEN",
        "SSH_AUTH_SOCK",
        "DYLD_INSERT_LIBRARIES",
        "OPENAI_API_KEY",
        "CLAUDECODE",
        "CLAUDE_CODE",
    ] {
        assert!(!receives(TEST_CLAUDE, name), "{name}");
    }
    for name in ["GITHUB_TOKEN", "ANTHROPIC_API_KEY", "AWS_SECRET_ACCESS_KEY"] {
        assert!(!receives(TEST_CODEX, name), "{name}");
        assert!(!receives(TEST_AGY, name), "{name}");
    }
}

#[test]
fn provider_messages_stay_out_of_chat_and_prompt_failures() {
    let claude = r#"{"type":"result","subtype":"success","is_error":true,"result":"secret token","session_id":"abc-123"}"#;
    let failed = concat!(
        r#"{"type":"thread.started","thread_id":"t-1"}"#,
        "\n",
        r#"{"type":"turn.failed","error":{"message":"secret token"}}"#,
    );
    let error = r#"{"type":"error","message":"secret token"}"#;

    for failure in [
        claude::parse_claude(claude).unwrap_err(),
        claude::parse_prompt(claude, AnswerShape::Text).unwrap_err(),
        codex::parse_chat(failed, None).unwrap_err(),
        codex::parse_prompt(failed, AnswerShape::Text).unwrap_err(),
        codex::parse_chat(error, None).unwrap_err(),
        codex::parse_prompt(error, AnswerShape::Text).unwrap_err(),
    ] {
        assert!(matches!(
            failure,
            AssistantError::Failed(reason) if reason == "the provider reported an error"
        ));
    }
}

#[test]
fn a_reply_in_the_wrong_shape_stays_out_of_every_parse_error() {
    let reply = "the meeting moved to Friday";
    let bare = format!("{reply:?}");
    let errors = [
        claude::parse_claude(&bare)
            .map(|_| ())
            .unwrap_err()
            .to_string(),
        claude::parse_prompt(&bare, AnswerShape::Text)
            .map(|_| ())
            .unwrap_err()
            .to_string(),
        codex::parse_chat(&bare, None)
            .map(|_| ())
            .unwrap_err()
            .to_string(),
        format!(
            "{:?}",
            step(
                claude::step,
                &format!(r#"{{"type":"assistant","message":{{"content":{bare}}}}}"#),
            )
            .unwrap_err()
        ),
    ];
    for error in errors {
        assert!(!error.contains("Friday"), "{error}");
    }
}

#[test]
fn preparation_shortens_the_deadline_but_not_the_reported_timeout() {
    let mut command = Command::new("sleep");
    command.arg("30");
    let timeout = Duration::from_secs(10);
    let cancel = CancelToken::never();
    let run = Run {
        preparation: timeout - Duration::from_millis(100),
        ..Run::new("", &cancel, timeout)
    };
    let started = Instant::now();
    let result = run.execute(command, None, |_| Ok(()));
    assert!(matches!(result, Err(AssistantError::Timeout(limit)) if limit == timeout));
    assert!(started.elapsed() < PATIENCE);
}

#[test]
fn prompt_commands_forward_only_explicit_models() {
    for model_id in [None, Some("provider/model:revision")] {
        let commands = [
            claude::prompt_command(
                Path::new("claude"),
                Path::new("/run"),
                model_id,
                AnswerShape::Text,
            ),
            codex::prompt_args(
                Command::new("codex"),
                Path::new("/run"),
                Path::new("/schema"),
                model_id,
            ),
        ];
        for command in commands {
            let args = argv(&command);
            let models: Vec<_> = args
                .windows(2)
                .filter(|pair| pair[0] == "--model")
                .map(|pair| pair[1].as_str())
                .collect();
            assert_eq!(models, model_id.into_iter().collect::<Vec<_>>());
        }
    }
}
