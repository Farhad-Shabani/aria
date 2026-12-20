use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use serde::Deserialize;

use super::{Login, Program, Reply, Tools, provider_failure, skills};
use crate::chat::{
    AssistantError, AssistantKind, AssistantModel, BrowserOpener, CommandLineApp, SessionSpec,
    SignInMethod, Step, TerminalSignIn, models, process::run_cli, prompt_run,
};

pub(in crate::chat) static PROGRAM: Program = Program {
    kind: AssistantKind::CommandLineApp(CommandLineApp {
        install_url: "https://learn.chatgpt.com/docs/codex/cli",
        sign_in_methods: &[SignInMethod::Browser, SignInMethod::DeviceCode],
        browser: BrowserOpener::Client,
        exclusive: true,
        permission: Some(
            "turn on device code sign-in in your ChatGPT security settings, or ask your \
             workspace administrator",
        ),
        terminal: TerminalSignIn {
            command: "codex login",
            replaces: true,
        },
        status_command: "codex login status",
    }),
    binary: "codex",
    login: Login::Codex,
    status_args: &["login", "status"],
    sign_in_fix: "run `codex login` in Terminal",
    signed_out: |stdout, stderr| stdout.is_empty() && stderr.trim_ascii() == b"Not logged in",
    extra_variable: |name| name.starts_with("OPENAI_") || name.starts_with("CODEX_"),
};

const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(10);

// Codex has no single switch for "no tools", so these are deny-lists: a
// tool a Codex upgrade adds stays on until it is listed here.
//
// Every run turns these off. Each acts outside the sandbox or does more
// than read.
const TOOLS_OFF: &[&str] = &[
    "features.image_generation=false",
    "features.multi_agent=false",
    // The model catalog turns the subagent tools on per model. No
    // `features` key turns them off.
    "agents.enabled=false",
    "features.goals=false",
    "features.hooks=false",
    "features.sleep_tool=false",
    "features.tool_suggest=false",
    "features.apps=false",
    "features.plugins=false",
    "features.skill_mcp_dependency_install=false",
    "features.browser_use=false",
    "features.computer_use=false",
    "features.in_app_browser=false",
    "web_search=\"disabled\"",
];

// A chat turn reads files and its AGENTS.md files with these, so only
// `Tools::Off` sets them. The code-mode host runs the shell tool, so
// without it nothing can read.
const READING_OFF: &[&str] = &[
    "features.shell_tool=false",
    "features.unified_exec=false",
    "features.code_mode_host=false",
    "features.view_image=false",
    "features.skill_search=false",
    "project_doc_max_bytes=0",
];

pub(super) fn chat_command(
    binary: &Path,
    spec: SessionSpec<'_>,
    cancel: &CancelToken,
) -> Result<Command, AssistantError> {
    let mut command = exec_command(binary, spec.workdir, None, Tools::Reading, cancel)?;
    match spec.resume {
        // A resumed thread keeps the directory it started in;
        // `resume` takes no `--cd`.
        Some(resume) => command.args(["resume", resume]),
        None => command.arg("--cd").arg(spec.workdir),
    };
    if let Some(model_id) = spec.model_id {
        command.args(["--model", model_id]);
    }
    command.args(["--skip-git-repo-check", "--json", "-"]);
    Ok(command)
}

pub(super) fn prompt_command(
    binary: &Path,
    workdir: &Path,
    user_home: &Path,
    model_id: Option<&str>,
    cancel: &CancelToken,
) -> Result<Command, AssistantError> {
    let schema = workdir.join("schema.json");
    std::fs::write(&schema, prompt_run::SCHEMA).map_err(AssistantError::RunDirectory)?;
    let home = prompt_home(workdir, user_home)?;
    let exec = exec_command(binary, workdir, Some(&home), Tools::Off, cancel)?;
    Ok(prompt_args(exec, workdir, &schema, model_id))
}

pub(super) fn prompt_args(
    mut exec: Command,
    workdir: &Path,
    schema: &Path,
    model_id: Option<&str>,
) -> Command {
    exec.arg("--ephemeral")
        .arg("--cd")
        .arg(workdir)
        .arg("--skip-git-repo-check");
    if let Some(model_id) = model_id {
        exec.args(["--model", model_id]);
    }
    exec.arg("--output-schema")
        .arg(schema)
        .args(["--json", "-"]);
    exec
}

/// Codex reads the user's instructions (AGENTS.md) from its home. A home
/// holding only links to the login and the config keeps them out, while
/// the config's provider, endpoints and credential store still apply.
fn prompt_home(run: &Path, user_home: &Path) -> Result<PathBuf, AssistantError> {
    let home = run.join("codex-home");
    std::fs::create_dir(&home).map_err(AssistantError::RunDirectory)?;
    // A missing login means an API key in the environment, or no login at
    // all, which the CLI reports itself. A missing config means defaults.
    for name in ["auth.json", "config.toml"] {
        let file = user_home.join(name);
        if file.is_file() {
            std::os::unix::fs::symlink(file, home.join(name))
                .map_err(AssistantError::RunDirectory)?;
        }
    }
    Ok(home)
}

/// `codex exec`, held to `tools`, in `workdir`. Every setting goes before
/// the subcommand, so the `mcp list` that names the servers to turn off
/// reads the same config as the run. `None` keeps the daemon's
/// `CODEX_HOME`. A list that fails or can't be read stops the run.
fn exec_command(
    binary: &Path,
    workdir: &Path,
    home: Option<&Path>,
    tools: Tools,
    cancel: &CancelToken,
) -> Result<Command, AssistantError> {
    let codex = || {
        let mut command = PROGRAM.command(binary);
        command.current_dir(workdir);
        if let Some(home) = home {
            command.env("CODEX_HOME", home);
        }
        let reading = match tools {
            Tools::Off => READING_OFF,
            Tools::Reading => &[],
        };
        // A resumed thread doesn't keep the sandbox it started with.
        command.args(["--config", "sandbox_mode=\"read-only\""]);
        for setting in TOOLS_OFF.iter().chain(reading) {
            command.args(["--config", setting]);
        }
        command
    };

    let mut listing = codex();
    listing.args(["mcp", "list", "--json"]);
    let output = run_cli(&mut listing, "", None, cancel, MCP_LIST_TIMEOUT)?;
    if !output.status.success() {
        return output.reply(Err(AssistantError::Malformed(
            "the MCP server list did not finish".to_owned(),
        )));
    }
    #[derive(Deserialize)]
    struct Server {
        name: String,
    }
    let servers: Vec<Server> = serde_json::from_str(&output.stdout).map_err(|_| {
        AssistantError::Malformed("the MCP server list could not be read".to_owned())
    })?;

    let mut exec = codex();
    for server in servers {
        // A name is a TOML key, so one with a dot or a quote stays one key.
        let key = toml_edit::Key::new(server.name);
        exec.arg("--config")
            .arg(format!("mcp_servers.{}.enabled=false", key.display_repr()));
    }
    exec.args(["exec", "--ignore-rules"]);
    Ok(exec)
}

pub(super) fn models(
    mut command: Command,
    cancel: &CancelToken,
) -> Result<Vec<AssistantModel>, AssistantError> {
    command.args(["debug", "models"]);
    models::discover(command, "", parse_models, cancel)
}

#[derive(Deserialize)]
struct Catalog {
    models: Vec<Model>,
}

#[derive(Deserialize)]
struct Model {
    slug: String,
    display_name: String,
    visibility: String,
    priority: i64,
}

fn parse_models(stdout: &str) -> Result<Vec<AssistantModel>, AssistantError> {
    let mut catalog: Catalog = serde_json::from_str(stdout)
        .map_err(|_| AssistantError::Malformed("the model list could not be read".to_owned()))?;
    catalog.models.retain(|model| model.visibility == "list");
    catalog.models.sort_by_key(|model| model.priority);
    Ok(catalog
        .models
        .into_iter()
        .map(|model| AssistantModel {
            id: model.slug,
            name: model.display_name,
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "thread.started")]
    ThreadStarted { thread_id: String },
    #[serde(rename = "item.started")]
    ItemStarted { item: Item },
    #[serde(rename = "item.completed")]
    ItemCompleted { item: Item },
    #[serde(rename = "turn.completed")]
    TurnCompleted,
    #[serde(rename = "turn.failed", alias = "error")]
    Failed,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum Item {
    #[serde(rename = "agent_message")]
    AgentMessage { text: String },
    #[serde(rename = "reasoning")]
    Reasoning,
    #[serde(rename = "command_execution")]
    CommandExecution,
    #[serde(rename = "mcp_tool_call")]
    McpToolCall,
    #[serde(rename = "web_search")]
    WebSearch,
    #[serde(other)]
    Other,
}

pub(super) fn parse_chat(stdout: &str, resumed: Option<&str>) -> Result<Reply, AssistantError> {
    let mut thread_id = resumed.map(str::to_owned);
    let mut text = None;
    for event in events(stdout) {
        match event? {
            Event::ThreadStarted { thread_id: id } => thread_id = Some(id),
            Event::ItemCompleted {
                item: Item::AgentMessage { text: message },
            } => text = Some(message),
            Event::Failed => return Err(provider_failure()),
            Event::ItemStarted { .. }
            | Event::ItemCompleted { .. }
            | Event::TurnCompleted
            | Event::Other => {}
        }
    }
    Ok(Reply {
        text: text.ok_or_else(|| AssistantError::Malformed("no assistant reply".to_owned()))?,
        session_id: thread_id
            .ok_or_else(|| AssistantError::Malformed("no thread id".to_owned()))?,
    })
}

/// The answer is the last assistant message of a completed turn; earlier ones
/// may be the assistant narrating what it is about to do.
pub(super) fn parse_prompt(stdout: &str) -> Result<String, AssistantError> {
    let mut last_message = None;
    let mut completed = false;
    for event in events(stdout) {
        match event? {
            Event::ItemCompleted {
                item: Item::AgentMessage { text },
            } => last_message = Some(text),
            Event::TurnCompleted => completed = true,
            Event::Failed => return Err(provider_failure()),
            Event::ThreadStarted { .. }
            | Event::ItemStarted { .. }
            | Event::ItemCompleted { .. }
            | Event::Other => {}
        }
    }
    if !completed {
        return Err(AssistantError::Malformed(
            "the turn did not complete".to_owned(),
        ));
    }
    let message =
        last_message.ok_or_else(|| AssistantError::Malformed("no assistant reply".to_owned()))?;
    let answer = serde_json::from_str(&message)
        .map_err(|_| AssistantError::Malformed("the assistant reply is not JSON".to_owned()))?;
    prompt_run::answer_text(answer)
}

fn events(stdout: &str) -> impl Iterator<Item = Result<Event, AssistantError>> + '_ {
    stdout
        .lines()
        .enumerate()
        .filter(|(_index, line)| !line.trim().is_empty())
        .map(|(index, line)| {
            // Neither the line nor serde's message, which can quote it: it
            // may be the reply.
            serde_json::from_str(line).map_err(|_| {
                AssistantError::Malformed(format!("line {} is not a codex event", index + 1))
            })
        })
}

pub(super) fn step(line: &str, home: &Path) -> Result<Option<Step>, serde_json::Error> {
    Ok(match serde_json::from_str(line)? {
        Event::ItemStarted { item } => match item {
            Item::Reasoning => Some(Step::Thinking),
            Item::CommandExecution | Item::McpToolCall => Some(Step::Running),
            Item::WebSearch => Some(Step::Searching),
            Item::AgentMessage { .. } | Item::Other => None,
        },
        Event::ItemCompleted {
            item: Item::CommandExecution,
        } if line.contains("SKILL.md") => skill_read(line, home),
        _ => None,
    })
}

// Codex reports command results, not skill calls. Match the returned instructions
// to a single skill path without guessing which shell or reader produced them.
fn skill_read(line: &str, home: &Path) -> Option<Step> {
    #[derive(Deserialize)]
    struct Completed {
        item: CommandResult,
    }
    #[derive(Deserialize)]
    struct CommandResult {
        status: String,
        exit_code: i32,
        command: String,
        aggregated_output: String,
    }
    let Completed { item } = serde_json::from_str(line).ok()?;
    if item.status != "completed"
        || item.exit_code != 0
        || item.aggregated_output.len() as u64 > skills::MAX_SKILL_BYTES
    {
        return None;
    }
    let (folder, tail) = item.command.split_once("/SKILL.md")?;
    if folder.contains(['\n', ';', '|', '&', '<', '>', '`', '$'])
        || !tail.trim_matches([' ', '\'', '"']).is_empty()
    {
        return None;
    }
    let (owner, name) = folder.rsplit_once("/skills/")?;
    let in_codex_home = home.is_absolute()
        && home.to_str().is_some_and(|path| {
            owner
                .strip_suffix(path)
                .is_some_and(|prefix| prefix.ends_with([' ', '\'', '"']))
        });
    if !(owner.ends_with("/.agents") || in_codex_home) || !skills::valid_name(name) {
        return None;
    }
    let (header, _) = skills::parse(name, &item.aggregated_output)?;
    header.name.map(|name| Step::skill(&name))
}

#[cfg(test)]
mod tests {
    use super::super::{
        Cli, CliAssistant,
        tests::{TEST_CODEX, argv},
    };
    use super::*;
    use crate::chat::{
        Assistant, PromptRun, Session, StepSink, cli_child::testing::fake_executable,
    };

    struct IgnoredSteps;

    impl StepSink for IgnoredSteps {
        fn step(&mut self, _step: Step) {}
    }

    /// A stand-in `codex` that answers `mcp list` with `servers`. An `exec`
    /// logs its `CODEX_HOME`, what that home holds, and its arguments to
    /// `exec.log`, then replies as a completed turn.
    fn fake_codex(directory: &Path, servers: &str) -> PathBuf {
        let log = directory.join("exec.log");
        fake_executable(
            directory,
            "codex",
            &format!(
                r#"case " $* " in
      *" mcp list "*) printf '%s' '{servers}'; exit ;;
    esac
    printf 'home=%s\n' "$CODEX_HOME" > '{log}'
    printf 'held=%s\n' "$(ls "$CODEX_HOME" 2>/dev/null | tr '\n' ' ')" >> '{log}'
    printf '%s\n' "$@" >> '{log}'
    cat > /dev/null
    echo '{{"type":"thread.started","thread_id":"t-1"}}'
    echo '{{"type":"item.completed","item":{{"id":"i0","type":"agent_message","text":"{{\"text\":\"ok\"}}"}}}}'
    echo '{{"type":"turn.completed","usage":{{}}}}'
    "#,
                log = log.display()
            ),
        )
    }

    /// The logged arguments, split at `exec`: the settings before it, and
    /// the subcommand with its own arguments.
    fn exec_log(directory: &Path) -> (Vec<String>, Vec<String>) {
        let log = std::fs::read_to_string(directory.join("exec.log")).unwrap_or_default();
        let mut args: Vec<String> = log.lines().skip(2).map(str::to_owned).collect();
        let exec = args
            .iter()
            .position(|arg| arg == "exec")
            .unwrap_or(args.len());
        let subcommand = args.split_off(exec);
        (args, subcommand)
    }

    fn sets(settings: &[String], setting: &str) -> bool {
        settings
            .windows(2)
            .any(|pair| pair == ["--config", setting])
    }

    #[test]
    fn a_codex_chat_turn_turns_off_each_listed_server_and_keeps_reading() {
        let directory = tempfile::tempdir().unwrap();
        let workdir = directory.path().to_str().unwrap();
        let codex = fake_codex(directory.path(), r#"[{"name":"node_repl"},{"name":"a.b"}]"#);

        for (resume, model_id, expected) in [
            (None, None, vec!["exec", "--ignore-rules", "--cd", workdir]),
            (
                Some("t-1"),
                Some("mini"),
                vec!["exec", "--ignore-rules", "resume", "t-1", "--model", "mini"],
            ),
        ] {
            CliAssistant {
                binary: codex.clone().into(),
                cli: TEST_CODEX,
            }
            .open(SessionSpec {
                workdir: directory.path(),
                model_id,
                resume,
            })
            .prompt(
                "hi",
                &mut IgnoredSteps,
                &CancelToken::never(),
                Duration::from_secs(10),
            )
            .unwrap();

            let (settings, subcommand) = exec_log(directory.path());
            assert!(
                subcommand.starts_with(
                    &expected
                        .iter()
                        .map(|arg| arg.to_string())
                        .collect::<Vec<_>>()
                ),
                "{subcommand:?}"
            );
            assert!(
                subcommand.ends_with(&["--json".into(), "-".into()]),
                "{subcommand:?}"
            );
            for setting in [
                "sandbox_mode=\"read-only\"",
                "features.apps=false",
                "agents.enabled=false",
                "mcp_servers.node_repl.enabled=false",
                "mcp_servers.\"a.b\".enabled=false",
            ] {
                assert!(sets(&settings, setting), "{setting} in {settings:?}");
            }
            for setting in ["features.shell_tool=false", "features.code_mode_host=false"] {
                assert!(!sets(&settings, setting), "{setting} in {settings:?}");
            }
        }
    }

    #[test]
    fn a_codex_chat_turn_does_not_run_when_its_mcp_servers_cannot_be_listed() {
        let directory = tempfile::tempdir().unwrap();
        let codex = fake_codex(directory.path(), "not json");

        let chatted = CliAssistant {
            binary: codex.into(),
            cli: TEST_CODEX,
        }
        .open(SessionSpec {
            workdir: directory.path(),
            model_id: None,
            resume: None,
        })
        .prompt(
            "hi",
            &mut IgnoredSteps,
            &CancelToken::never(),
            Duration::from_secs(10),
        );

        assert!(
            matches!(chatted, Err(AssistantError::Malformed(_))),
            "{chatted:?}"
        );
        assert!(!directory.path().join("exec.log").exists());
    }

    #[test]
    fn a_codex_prompt_run_borrows_the_login_and_config_and_turns_every_tool_off() {
        let directory = tempfile::tempdir().unwrap();
        let user_home = directory.path().join("user-codex");
        std::fs::create_dir(&user_home).unwrap();
        for name in ["auth.json", "config.toml", "AGENTS.md"] {
            std::fs::write(user_home.join(name), "").unwrap();
        }
        let codex = fake_codex(directory.path(), r#"[{"name":"node_repl"}]"#);

        let reply = CliAssistant {
            binary: codex.into(),
            cli: Cli::Codex(user_home),
        }
        .run_prompt(
            &PromptRun {
                model_id: None,
                kind: aria_settings::PromptKind::Rewrite,
                instructions: "Tidy it.",
                transcript: "hello",
            },
            &CancelToken::never(),
            Duration::from_secs(10),
        );

        assert_eq!(reply.unwrap(), "ok");
        let log = std::fs::read_to_string(directory.path().join("exec.log")).unwrap();
        assert_eq!(log.lines().nth(1), Some("held=auth.json config.toml "));
        let (settings, subcommand) = exec_log(directory.path());
        assert!(
            subcommand.starts_with(&["exec".into(), "--ignore-rules".into(), "--ephemeral".into()]),
            "{subcommand:?}"
        );
        for setting in [
            "sandbox_mode=\"read-only\"",
            "features.shell_tool=false",
            "project_doc_max_bytes=0",
            "mcp_servers.node_repl.enabled=false",
        ] {
            assert!(sets(&settings, setting), "{setting} in {settings:?}");
        }
    }

    /// Runs against the user's own Codex config, which chat turns and
    /// prompt runs both keep.
    #[test]
    #[ignore = "live: runs the installed codex CLI"]
    fn a_confined_codex_run_shows_the_model_no_tool_beyond_its_own() {
        const ALLOWED: &[&str] = &[
            "functions.exec",
            "functions.wait",
            "functions.request_user_input",
            "functions.request_user_input_async",
            "functions.send_message_to_user_async",
        ];
        fn names(tools: &[serde_json::Value], prefix: &str, into: &mut Vec<String>) {
            for tool in tools {
                let name = format!("{prefix}{}", tool["name"].as_str().unwrap_or("?"));
                match tool["tools"].as_array() {
                    Some(nested) => names(nested, &format!("{name}."), into),
                    None => into.push(name),
                }
            }
        }
        let never = CancelToken::never();
        let workdir = tempfile::tempdir().unwrap();
        for tools in [Tools::Off, Tools::Reading] {
            let exec = exec_command(
                Path::new(PROGRAM.binary),
                workdir.path(),
                None,
                tools,
                &never,
            )
            .unwrap();
            let args = argv(&exec);
            let settings = &args[..args.iter().position(|arg| arg == "exec").unwrap()];
            let run = |subcommand: &[&str]| {
                let mut command = PROGRAM.command(Path::new(PROGRAM.binary));
                command
                    .args(settings)
                    .args(subcommand)
                    .current_dir(workdir.path());
                let output =
                    run_cli(&mut command, "", None, &never, Duration::from_secs(60)).unwrap();
                assert!(output.status.success(), "{}", output.status);
                serde_json::from_str::<Vec<serde_json::Value>>(&output.stdout).unwrap()
            };

            let mut seen = Vec::new();
            for item in run(&["debug", "prompt-input", "hi"]) {
                if item["type"] == "additional_tools" {
                    names(item["tools"].as_array().unwrap(), "", &mut seen);
                }
            }
            seen.retain(|name| !ALLOWED.contains(&name.as_str()));
            assert!(seen.is_empty(), "{tools:?} shows {seen:?}");

            // A lazily started MCP server stays out of the prompt input,
            // so Codex's own list is what shows it is off.
            let running: Vec<_> = run(&["mcp", "list", "--json"])
                .into_iter()
                .filter(|server| server["enabled"] != false)
                .map(|server| server["name"].clone())
                .collect();
            assert!(running.is_empty(), "{tools:?} keeps {running:?}");
        }
    }

    #[test]
    fn codex_lines_map_to_steps_by_item() {
        let decode = |line: &str| step(line, Path::new("/test"));
        let cases = [
            (
                r#"{"type":"item.started","item":{"id":"i1","type":"reasoning"}}"#,
                Some(Step::Thinking),
            ),
            (
                r#"{"type":"item.started","item":{"id":"i2","type":"command_execution","command":"ls"}}"#,
                Some(Step::Running),
            ),
            (
                r#"{"type":"item.started","item":{"id":"i3","type":"web_search"}}"#,
                Some(Step::Searching),
            ),
            (
                r#"{"type":"item.started","item":{"id":"i4","type":"agent_message","text":"x"}}"#,
                None,
            ),
            (
                r#"{"type":"item.completed","item":{"id":"i2","type":"command_execution"}}"#,
                None,
            ),
            (r#"{"type":"turn.started"}"#, None),
        ];
        for (line, expected) in cases {
            assert_eq!(
                super::super::step(decode, line).expect("json"),
                expected,
                "{line}"
            );
        }
        assert!(super::super::step(decode, "{").is_err());
    }

    #[test]
    fn codex_names_only_confirmed_skill_reads() {
        let read = |command: &str, status: &str, code: i32, output: &str| {
            let event = serde_json::json!({"type":"item.completed","item":{
                "type":"command_execution","command":command,"status":status,
                "exit_code":code,"aggregated_output":output
            }});
            step(&event.to_string(), Path::new("/codex home")).unwrap()
        };
        let text = "---\nname: draft\ndescription: Write a message\n---\nKeep it short.";
        let command = "/bin/zsh -lc 'cat /user/.agents/skills/draft/SKILL.md'";
        for cmd in [
            command,
            r#"cat "/codex home/skills/draft/SKILL.md""#,
            r#"/usr/bin/fish -c 'sed -n "1,200p" "/user/.agents/skills/draft/SKILL.md"'"#,
            "less -F /user/.agents/skills/draft/SKILL.md",
        ] {
            assert_eq!(read(cmd, "completed", 0, text), Some(Step::skill("draft")));
        }
        let synced = "/user/.agents/skills/synced/SKILL.md";
        assert_eq!(
            read(
                &format!("cat {synced}"),
                "completed",
                0,
                &text.replace("draft", "synced")
            ),
            Some(Step::skill("synced"))
        );
        for cmd in [
            "cat /project/draft/SKILL.md",
            "cat /user/.agents/skills/other/SKILL.md",
            "cat /user/.agents/skills/draft/SKILL.md.bak",
            "cat /other/codex home/skills/draft/SKILL.md",
            "cat /tmp/other && echo /user/.agents/skills/draft/SKILL.md",
            "cat /user/.agents/skills/draft/SKILL.md && ls",
            "cat /user/.agents/skills/draft/SKILL.md|/other/.agents/skills/draft/SKILL.md",
        ] {
            assert_eq!(read(cmd, "completed", 0, text), None, "{cmd}");
        }
        let path = "/user/.agents/skills/draft/SKILL.md";
        assert_eq!(read(&format!("echo {path}"), "completed", 0, path), None);
        let header = text.lines().take(4).collect::<Vec<_>>().join("\n");
        assert_eq!(
            read(&format!("head -n 4 {path}"), "completed", 0, &header),
            None
        );
        assert_eq!(read(command, "failed", 0, text), None);
        assert_eq!(read(command, "completed", 1, text), None);
        assert_eq!(read(command, "completed", 0, "not instructions"), None);
    }

    #[test]
    fn codex_events_yield_the_last_message_and_the_thread() {
        let stdout = concat!(
            r#"{"type":"thread.started","thread_id":"t-1"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"i1","type":"reasoning","text":"thinking"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"first"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"hi"}}"#,
            "\n",
            r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#,
            "\n",
        );

        let reply = parse_chat(stdout, None).expect("the events should parse");

        assert_eq!(reply.text, "hi");
        assert_eq!(reply.session_id, "t-1");
    }

    #[test]
    fn a_resumed_codex_thread_keeps_its_id_when_no_event_names_one() {
        let stdout = r#"{"type":"item.completed","item":{"type":"agent_message","text":"again"}}"#;

        let reply = parse_chat(stdout, Some("t-9")).expect("the events should parse");

        assert_eq!(reply.session_id, "t-9");
    }

    #[test]
    fn malformed_codex_output_is_not_quoted_back() {
        let stdout = "the user's secret reply\n";

        match parse_chat(stdout, None).expect_err("prose is not an event") {
            AssistantError::Malformed(message) => {
                assert!(message.starts_with("line 1"), "{message}");
                assert!(!message.contains("secret"), "{message}");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn codex_output_without_a_message_is_malformed() {
        let stdout = r#"{"type":"thread.started","thread_id":"t-1"}"#;

        assert!(matches!(
            parse_chat(stdout, None),
            Err(AssistantError::Malformed(_))
        ));
    }

    #[test]
    fn a_codex_prompt_run_takes_the_last_message_of_a_completed_turn() {
        let stdout = [
                r#"{"type":"thread.started","thread_id":"t-1"}"#,
                r#"{"type":"item.completed","item":{"id":"i0","type":"agent_message","text":"I'll clean this up."}}"#,
                r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"{\"text\":\"Send it by Friday.\"}"}}"#,
                r#"{"type":"turn.completed","usage":{}}"#,
            ]
            .join("\n");

        assert_eq!(parse_prompt(&stdout).expect("text"), "Send it by Friday.");
    }

    #[test]
    fn a_codex_prompt_run_that_did_not_finish_cleanly_fails() {
        let message = r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"{\"text\":\"ok\"}"}}"#;
        let unfinished = message.to_owned();
        let failed = format!(
            "{message}\n{}",
            r#"{"type":"turn.failed","error":{"message":"secret token"}}"#
        );
        let prose = format!(
            "{}\n{}",
            r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"Sure!"}}"#,
            r#"{"type":"turn.completed"}"#
        );

        assert!(matches!(
            parse_prompt(&unfinished),
            Err(AssistantError::Malformed(_))
        ));
        assert!(matches!(
            parse_prompt(&failed),
            Err(AssistantError::Failed(reason)) if !reason.contains("secret")
        ));
        assert!(matches!(
            parse_prompt(&prose),
            Err(AssistantError::Malformed(_))
        ));
    }

    #[test]
    fn codex_models_hide_non_picker_entries_and_keep_catalog_order() {
        let models = parse_models(
                r#"{"models":[
                    {"slug":"later","display_name":"Later","visibility":"list","priority":2,"base_instructions":"ignored"},
                    {"slug":"hidden","display_name":"Hidden","visibility":"hidden","priority":0},
                    {"slug":"first","display_name":"First","visibility":"list","priority":1}
                ]}"#,
            )
            .unwrap();
        assert_eq!(
            models,
            vec![
                AssistantModel {
                    id: "first".into(),
                    name: "First".into()
                },
                AssistantModel {
                    id: "later".into(),
                    name: "Later".into()
                },
            ]
        );
        assert!(parse_models("not JSON").is_err());
        assert!(parse_models(r#"{"models":[{"slug":"missing-fields"}]}"#).is_err());
    }
}
