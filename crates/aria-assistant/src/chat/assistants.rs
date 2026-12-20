//! Assistants backed by one non-interactive CLI run per turn. The CLI keeps
//! the chat on disk. The session keeps only the id that continues it.
//!
//! Every run is limited to its [`Tools`]. No CLI runs hooks or starts
//! MCP servers, the user's or the checkout's: a turn may land in a repo
//! nobody has vetted, and an MCP server runs outside the sandbox. Codex
//! keeps the rest of the user's config, so its provider, endpoints and
//! credential store still apply.
//!
//! Instructions still reach a chat turn: skills, Claude's CLAUDE.md files,
//! and Codex's AGENTS.md from the user's Codex home and the checkout. A
//! Codex prompt run keeps the AGENTS.md files out.

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_settings::config::AssistantId;
use serde::Deserialize;

use super::antigravity;
use super::cli_child::{self, Capture, CliError, Exited, Input};
use super::process::run_cli;
use super::prompt_run::{self, PromptRun};
use super::sign_in::{self, SIGN_IN_TIMEOUT};
use super::{
    Assistant, AssistantError, AssistantKind, AssistantModel, AssistantStatus, BrowserOpener,
    CommandLineApp, Session, SessionSpec, SignInError, SignInMethod, SignInProgress, Step,
    StepSink, TerminalSignIn,
};

const CLAUDE_BINARY: &str = "claude";
const CODEX_BINARY: &str = "codex";
const AGY_BINARY: &str = "agy";

// What a CLI needs to find its config, sign in, and reach its API. Anything
// else in the daemon's environment, such as an unrelated token, stays out.
// Claude finds its Keychain login through `USER`.
const SHARED_VARIABLES: &[&str] = &["PATH", "HOME", "USER", "TMPDIR"];
const CLAUDE_PREFIXES: &[&str] = &["ANTHROPIC_", "CLAUDE_", "CLOUD_ML_", "AWS_", "GOOGLE_"];
const CODEX_PREFIXES: &[&str] = &["OPENAI_", "CODEX_"];
const NESTING_VARIABLES: &[&str] = &["CLAUDECODE", "CLAUDE_CODE"];

const MCP_LIST_TIMEOUT: Duration = Duration::from_secs(10);

const READY_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

// Codex has no single switch for "no tools", so these are deny-lists: a
// tool a Codex upgrade adds stays on until it is listed here.
//
// Every run turns these off. Each acts outside the sandbox or does more
// than read.
const CODEX_TOOLS_OFF: &[&str] = &[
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
const CODEX_READING_OFF: &[&str] = &[
    "features.shell_tool=false",
    "features.unified_exec=false",
    "features.code_mode_host=false",
    "features.view_image=false",
    "features.skill_search=false",
    "project_doc_max_bytes=0",
];

/// What a CLI run may use besides the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tools {
    Off,
    /// Reading files and loading a skill.
    Reading,
}

/// `claude` with only the environment it needs.
pub(crate) fn claude_without_tools() -> Command {
    let mut command = Cli::Claude.command(Path::new(CLAUDE_BINARY));
    confine_claude(&mut command, Tools::Off);
    command
}

/// `--restricted` ignores user, project and local settings, and
/// `--strict-mcp-config` every MCP server.
fn confine_claude(command: &mut Command, tools: Tools) {
    let allowed = match tools {
        Tools::Off => "",
        Tools::Reading => "Read,Glob,Grep,Skill",
    };
    command.args(["--restricted", "--strict-mcp-config", "--tools", allowed]);
}

const fn browser_app(
    install_url: &'static str,
    login: &'static str,
    status_command: &'static str,
) -> AssistantKind {
    AssistantKind::CommandLineApp(CommandLineApp {
        install_url,
        sign_in_methods: &[SignInMethod::Browser],
        browser: BrowserOpener::App,
        exclusive: false,
        permission: None,
        terminal: TerminalSignIn {
            command: login,
            replaces: false,
        },
        status_command,
    })
}

pub(super) const CLAUDE: AssistantKind = browser_app(
    "https://code.claude.com/docs/en/setup",
    "claude auth login",
    "claude auth status",
);
pub(super) const ANTIGRAVITY: AssistantKind = browser_app(
    "https://antigravity.google/download/#antigravity-cli",
    "agy login",
    "agy login --status",
);
pub(super) const CODEX: AssistantKind = AssistantKind::CommandLineApp(CommandLineApp {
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
});

#[derive(Clone)]
pub struct CliAssistant {
    binary: PathBuf,
    cli: Cli,
}

impl CliAssistant {
    pub fn for_id(id: AssistantId, home: &Path, codex_home: &Path) -> Option<Self> {
        let cli = match id {
            AssistantId::ClaudeCode => Cli::Claude,
            AssistantId::Codex => Cli::Codex(codex_home.into()),
            AssistantId::Antigravity => Cli::Antigravity(home.into()),
            AssistantId::LocalModel => return None,
        };
        Some(Self {
            binary: cli.binary_name().into(),
            cli,
        })
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn with_binary(mut self, binary: PathBuf) -> Self {
        self.binary = binary;
        self
    }
}

impl Assistant for CliAssistant {
    type Session = CliSession;

    fn sign_in(
        &self,
        method: SignInMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(SignInProgress),
    ) -> Result<(), SignInError> {
        let command = self
            .cli
            .account_command(&self.binary)
            .map_err(|_| SignInError::Failed)?;
        let args: &[&str] = match self.cli {
            Cli::Claude => &["auth", "login"],
            Cli::Antigravity(_) => &["login"],
            Cli::Codex(_) => {
                return sign_in::codex::sign_in(command, method, SIGN_IN_TIMEOUT, cancel, progress);
            }
        };
        sign_in::browser::sign_in(command, args, method, SIGN_IN_TIMEOUT, cancel)
    }

    fn models(&self, cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
        let mut command = self.cli.account_command(&self.binary)?;
        match self.cli {
            Cli::Claude => {
                command.arg("-p");
                confine_claude(&mut command, Tools::Off);
                command
                    .args(["--no-session-persistence", "--input-format", "stream-json"])
                    .args(["--output-format", "stream-json", "--verbose"])
                    .env_remove("CLAUDE_CODE_ENTRYPOINT");
                super::models::discover(
                    command,
                    "{\"type\":\"control_request\",\"request_id\":\"aria-model-list\",\"request\":{\"subtype\":\"initialize\",\"hooks\":{}}}\n",
                    super::models::parse_claude,
                    cancel,
                )
            }
            Cli::Codex(_) => {
                command.args(["debug", "models"]);
                super::models::discover(command, "", super::models::parse_codex, cancel)
            }
            Cli::Antigravity(_) => {
                command.arg("models");
                super::models::discover(command, "", super::models::parse_antigravity, cancel)
            }
        }
    }

    fn check_ready(&self, cancel: &CancelToken) -> AssistantStatus {
        self.cli.check_ready(&self.binary, cancel)
    }

    fn open(&self, spec: SessionSpec<'_>) -> Self::Session {
        CliSession::new(self.cli.clone(), self.binary.clone(), spec)
    }

    fn run_prompt(
        &self,
        request: &PromptRun<'_>,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<String, AssistantError> {
        let run = run_directory("aria-prompt-")?;
        let mut command = match &self.cli {
            Cli::Claude => claude_prompt_command(&self.binary, run.path(), request.model_id),
            Cli::Codex(user_home) => {
                let schema = run.path().join("schema.json");
                std::fs::write(&schema, prompt_run::SCHEMA)
                    .map_err(AssistantError::RunDirectory)?;
                let home = codex_home_for(run.path(), user_home)?;
                let exec = codex_exec(&self.binary, run.path(), Some(&home), Tools::Off, cancel)?;
                codex_prompt_command(exec, run.path(), &schema, request.model_id)
            }
            Cli::Antigravity(home) => {
                let mut command = self.cli.command(&self.binary);
                antigravity::configure(
                    &mut command,
                    run.path(),
                    home,
                    None,
                    request.model_id,
                    None,
                )?;
                command
            }
        };
        let prompt = request.prompt();
        let input = self.cli.input(&prompt);
        let output = run_cli(&mut command, &input, |_| {}, cancel, timeout)?;
        output.reply(match self.cli {
            Cli::Claude => parse_claude_prompt(&output.stdout),
            Cli::Codex(_) => parse_codex_prompt(&output.stdout),
            Cli::Antigravity(_) => antigravity::parse(&output, Tools::Off, None).map(|r| r.text),
        })
    }
}

/// An empty directory of Aria's own for one CLI run, so no checkout's
/// instructions or settings reach the assistant. Removed when dropped.
fn run_directory(prefix: &str) -> Result<tempfile::TempDir, AssistantError> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(AssistantError::RunDirectory)
}

/// Codex reads the user's instructions (AGENTS.md) from its home. A home
/// holding only links to the login and the config keeps them out, while
/// the config's provider, endpoints and credential store still apply.
fn codex_home_for(run: &Path, user_home: &Path) -> Result<PathBuf, AssistantError> {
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
fn codex_exec(
    binary: &Path,
    workdir: &Path,
    home: Option<&Path>,
    tools: Tools,
    cancel: &CancelToken,
) -> Result<Command, AssistantError> {
    let codex = || {
        let mut command = command_with(binary, std::env::vars_os(), codex_variable);
        command.current_dir(workdir);
        if let Some(home) = home {
            command.env("CODEX_HOME", home);
        }
        let reading = match tools {
            Tools::Off => CODEX_READING_OFF,
            Tools::Reading => &[],
        };
        // A resumed thread doesn't keep the sandbox it started with.
        command.args(["--config", "sandbox_mode=\"read-only\""]);
        for setting in CODEX_TOOLS_OFF.iter().chain(reading) {
            command.args(["--config", setting]);
        }
        command
    };

    let mut listing = codex();
    listing.args(["mcp", "list", "--json"]);
    let output = run_cli(&mut listing, "", |_| {}, cancel, MCP_LIST_TIMEOUT)?;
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

/// `structured_output` carries the answer.
fn claude_prompt_command(binary: &Path, workdir: &Path, model_id: Option<&str>) -> Command {
    let mut command = Cli::Claude.command(binary);
    command
        .args(["-p", "--output-format", "json"])
        .args(["--json-schema", prompt_run::SCHEMA])
        .arg("--no-session-persistence");
    confine_claude(&mut command, Tools::Off);
    command.current_dir(workdir);
    if let Some(model_id) = model_id {
        command.args(["--model", model_id]);
    }
    command
}

fn codex_prompt_command(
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

/// Fixed, since the CLI's own output may hold account details.
const UNFAMILIAR_STATUS: &str = "its status check gave an answer Aria doesn’t recognize";
const UNREADABLE_STATUS: &str = "its status check couldn’t be read";

/// Struct (not Value) so duplicate `loggedIn` or `authMethod` keys fail deserialization.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAuthStatus {
    logged_in: bool,
    auth_method: String,
}

#[derive(Clone, Debug)]
enum Cli {
    Claude,
    Codex(PathBuf),
    Antigravity(PathBuf),
}

fn codex_variable(name: &str) -> bool {
    CODEX_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

fn command_with(
    binary: &Path,
    environment: impl IntoIterator<Item = (OsString, OsString)>,
    extra: fn(&str) -> bool,
) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .envs(environment.into_iter().filter(|(name, _)| {
            name.to_str()
                .is_some_and(|name| SHARED_VARIABLES.contains(&name) || extra(name))
        }));
    command
}

impl Cli {
    fn binary_name(&self) -> &'static str {
        match self {
            Self::Claude => CLAUDE_BINARY,
            Self::Codex(_) => CODEX_BINARY,
            Self::Antigravity(_) => AGY_BINARY,
        }
    }

    fn input<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match self {
            Self::Antigravity(_) => Cow::Owned(antigravity::user_event(text)),
            Self::Claude | Self::Codex(_) => Cow::Borrowed(text),
        }
    }

    fn command(&self, binary: &Path) -> Command {
        command_with(binary, std::env::vars_os(), self.extra_variable())
    }

    fn account_command(&self, binary: &Path) -> Result<Command, AssistantError> {
        let mut command = self.command(binary);
        if let Self::Antigravity(user_home) = self {
            command.env(
                "HOME",
                antigravity::account_home(user_home).map_err(AssistantError::RunDirectory)?,
            );
        }
        Ok(command)
    }

    fn check_ready(&self, binary: &Path, cancel: &CancelToken) -> AssistantStatus {
        self.check_ready_within(binary, READY_CHECK_TIMEOUT, cancel)
    }

    fn check_ready_within(
        &self,
        binary: &Path,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> AssistantStatus {
        let directory = match run_directory("aria-status-") {
            Ok(directory) => directory,
            Err(error) => return AssistantStatus::Unchecked(error),
        };
        let mut command = match self.account_command(binary) {
            Ok(command) => command,
            Err(error) => return AssistantStatus::Unchecked(error),
        };
        command
            .args(self.status_args())
            .current_dir(directory.path());
        let deadline = Instant::now() + timeout;
        match cli_child::run(&mut command, Input::Null, Capture::Keep, deadline, cancel) {
            Ok(exited) => self.status_from(&exited),
            Err(CliError::Missing) => AssistantStatus::NotInstalled {
                binary: binary.to_owned(),
            },
            Err(CliError::Cancelled) => AssistantStatus::Unchecked(AssistantError::Cancelled),
            Err(CliError::TimedOut) => AssistantStatus::Unchecked(AssistantError::Timeout(timeout)),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "an assistant's status check failed");
                AssistantStatus::Unchecked(AssistantError::Failed(UNREADABLE_STATUS.to_owned()))
            }
        }
    }

    /// CLIs also exit 1 when they can't read their credentials, so
    /// only exit 1 with the exact signed-out answer is a sign-out.
    fn status_from(&self, exited: &Exited) -> AssistantStatus {
        match (exited.output_complete, exited.status.code()) {
            (true, Some(0)) => AssistantStatus::Ready,
            (true, Some(1)) if self.says_signed_out(&exited.stdout, &exited.stderr) => {
                AssistantStatus::SignedOut {
                    fix: self.sign_in_fix(),
                }
            }
            _ => AssistantStatus::Unchecked(AssistantError::Failed(UNFAMILIAR_STATUS.to_owned())),
        }
    }

    fn says_signed_out(&self, stdout: &[u8], stderr: &[u8]) -> bool {
        match self {
            Self::Claude => {
                let Ok(stdout) = str::from_utf8(stdout) else {
                    return false;
                };
                stderr.trim_ascii().is_empty()
                    && stdout.trim_ascii_start().starts_with('{')
                    && serde_json::from_str::<ClaudeAuthStatus>(stdout)
                        .is_ok_and(|status| !status.logged_in && status.auth_method == "none")
            }
            Self::Codex(_) => stdout.is_empty() && stderr.trim_ascii() == b"Not logged in",
            Self::Antigravity(_) => {
                stdout.is_empty()
                    && stderr.trim_ascii()
                        == b"Error: not signed in; run 'antigravity login' to sign in"
            }
        }
    }

    fn status_args(&self) -> [&'static str; 2] {
        match self {
            Self::Claude => ["auth", "status"],
            Self::Codex(_) => ["login", "status"],
            Self::Antigravity(_) => ["login", "--status"],
        }
    }

    fn sign_in_fix(&self) -> &'static str {
        match self {
            Self::Claude => "run `claude` in Terminal, then type `/login`",
            Self::Codex(_) => "run `codex login` in Terminal",
            Self::Antigravity(_) => "run `agy login` in Terminal",
        }
    }

    fn extra_variable(&self) -> fn(&str) -> bool {
        match self {
            // Inherited from a Claude Code session, these make the CLI
            // refuse to nest.
            Self::Claude => |name| {
                !NESTING_VARIABLES.contains(&name)
                    && CLAUDE_PREFIXES
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
            },
            Self::Codex(_) => codex_variable,
            Self::Antigravity(_) => |name| {
                cfg!(target_os = "linux")
                    && matches!(
                        name,
                        "DBUS_SESSION_BUS_ADDRESS"
                            | "XDG_RUNTIME_DIR"
                            | "DISPLAY"
                            | "WAYLAND_DISPLAY"
                    )
            },
        }
    }
}

/// A chat carried by one CLI run per turn. Only `resume` connects the
/// runs.
pub struct CliSession {
    cli: Cli,
    binary: PathBuf,
    workdir: PathBuf,
    model_id: Option<String>,
    resume: Option<String>,
}

impl CliSession {
    fn new(cli: Cli, binary: PathBuf, spec: SessionSpec<'_>) -> Self {
        Self {
            cli,
            binary,
            workdir: spec.workdir.to_path_buf(),
            model_id: spec.model_id.map(str::to_owned),
            resume: spec.resume.map(str::to_owned),
        }
    }

    /// A Codex turn asks Codex for its MCP servers before it runs.
    fn command(
        &self,
        cancel: &CancelToken,
    ) -> Result<(Command, Option<tempfile::TempDir>), AssistantError> {
        let mut command = match &self.cli {
            Cli::Claude => {
                let mut command = Cli::Claude.command(&self.binary);
                command.args(["-p", "--output-format", "stream-json", "--verbose"]);
                confine_claude(&mut command, Tools::Reading);
                if let Some(model_id) = &self.model_id {
                    command.args(["--model", model_id]);
                }
                if let Some(resume) = &self.resume {
                    command.args(["--resume", resume]);
                }
                command
            }
            Cli::Codex(_) => {
                let mut command =
                    codex_exec(&self.binary, &self.workdir, None, Tools::Reading, cancel)?;
                match &self.resume {
                    // A resumed thread keeps the directory it started in;
                    // `resume` takes no `--cd`.
                    Some(resume) => command.args(["resume", resume]),
                    None => command.arg("--cd").arg(&self.workdir),
                };
                if let Some(model_id) = &self.model_id {
                    command.args(["--model", model_id]);
                }
                command.args(["--skip-git-repo-check", "--json", "-"]);
                command
            }
            Cli::Antigravity(home) => {
                let run = run_directory("aria-chat-")?;
                let mut command = self.cli.command(&self.binary);
                antigravity::configure(
                    &mut command,
                    run.path(),
                    home,
                    Some(&self.workdir),
                    self.model_id.as_deref(),
                    self.resume.as_deref(),
                )?;
                return Ok((command, Some(run)));
            }
        };
        command.current_dir(&self.workdir);
        Ok((command, None))
    }
}

impl Session for CliSession {
    fn prompt(
        &mut self,
        text: &str,
        steps: &mut dyn StepSink,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<String, AssistantError> {
        let cli = &self.cli;
        let mut warned = false;
        let (mut command, _run) = self.command(cancel)?;
        let input = cli.input(text);
        let output = run_cli(
            &mut command,
            &input,
            |line: &str| match step(cli, line) {
                Ok(Some(step)) => steps.step(step),
                // One format drift is worth one line in the log, not one
                // per line of output, and never a failed chat.
                Err(Unparsed { column }) if !warned => {
                    warned = true;
                    tracing::warn!(
                        assistant = cli.binary_name(),
                        column,
                        "an assistant line was not understood"
                    );
                }
                Ok(None) | Err(_) => {}
            },
            cancel,
            timeout,
        )?;
        let parsed = match self.cli {
            Cli::Claude => parse_claude(&output.stdout),
            Cli::Codex(_) => parse_codex(&output.stdout, self.resume.as_deref()),
            Cli::Antigravity(_) => {
                antigravity::parse(&output, Tools::Reading, self.resume.as_deref())
            }
        };
        let reply = output.reply(parsed)?;
        self.resume = Some(reply.session_id);
        Ok(reply.text)
    }

    fn resume_id(&self) -> Option<&str> {
        self.resume.as_deref()
    }
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) text: String,
    pub(super) session_id: String,
}

pub(super) fn provider_failure() -> AssistantError {
    AssistantError::Failed("the provider reported an error".to_owned())
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClaudeEnvelope<'a> {
    #[serde(rename = "result")]
    Result {
        #[serde(default)]
        is_error: bool,
        #[serde(borrow, default)]
        result: Cow<'a, str>,
        #[serde(borrow)]
        session_id: Cow<'a, str>,
    },
    #[serde(other)]
    Other,
}

/// The stream ends with the envelope; everything before it was a step. A
/// stream with no envelope died early, whatever its last line says.
pub(crate) fn parse_claude(stdout: &str) -> Result<Reply, AssistantError> {
    let last = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default();
    let envelope: ClaudeEnvelope<'_> = serde_json::from_str(last)
        .map_err(|_| AssistantError::Malformed("the result is not an envelope".to_owned()))?;
    let ClaudeEnvelope::Result {
        is_error,
        result,
        session_id,
    } = envelope
    else {
        return Err(AssistantError::Malformed(
            "the stream has no result".to_owned(),
        ));
    };
    if is_error {
        return Err(provider_failure());
    }
    Ok(Reply {
        text: result.into_owned(),
        session_id: session_id.into_owned(),
    })
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClaudePromptEnvelope {
    #[serde(rename = "result")]
    Result {
        #[serde(default)]
        is_error: bool,
        structured_output: Option<serde_json::Value>,
    },
    #[serde(other)]
    Other,
}

/// `--output-format json` writes one envelope. The answer is its
/// `structured_output`; `result` holds the same object as a string.
fn parse_claude_prompt(stdout: &str) -> Result<String, AssistantError> {
    let envelope: ClaudePromptEnvelope = serde_json::from_str(stdout.trim())
        .map_err(|_| AssistantError::Malformed("the output is not an envelope".to_owned()))?;
    let ClaudePromptEnvelope::Result {
        is_error,
        structured_output,
    } = envelope
    else {
        return Err(AssistantError::Malformed(
            "the output has no result".to_owned(),
        ));
    };
    if is_error {
        return Err(provider_failure());
    }
    let answer = structured_output.ok_or_else(|| {
        AssistantError::Malformed("the result has no structured output".to_owned())
    })?;
    prompt_run::answer_text(answer)
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum CodexEvent {
    #[serde(rename = "thread.started")]
    ThreadStarted { thread_id: String },
    #[serde(rename = "item.started")]
    ItemStarted { item: CodexItem },
    #[serde(rename = "item.completed")]
    ItemCompleted { item: CodexItem },
    #[serde(rename = "turn.completed")]
    TurnCompleted,
    #[serde(rename = "turn.failed", alias = "error")]
    Failed,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum CodexItem {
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

fn parse_codex(stdout: &str, resumed: Option<&str>) -> Result<Reply, AssistantError> {
    let mut thread_id = resumed.map(str::to_owned);
    let mut text = None;
    for event in codex_events(stdout) {
        match event? {
            CodexEvent::ThreadStarted { thread_id: id } => thread_id = Some(id),
            CodexEvent::ItemCompleted {
                item: CodexItem::AgentMessage { text: message },
            } => text = Some(message),
            CodexEvent::Failed => return Err(provider_failure()),
            CodexEvent::ItemStarted { .. }
            | CodexEvent::ItemCompleted { .. }
            | CodexEvent::TurnCompleted
            | CodexEvent::Other => {}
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
fn parse_codex_prompt(stdout: &str) -> Result<String, AssistantError> {
    let mut last_message = None;
    let mut completed = false;
    for event in codex_events(stdout) {
        match event? {
            CodexEvent::ItemCompleted {
                item: CodexItem::AgentMessage { text },
            } => last_message = Some(text),
            CodexEvent::TurnCompleted => completed = true,
            CodexEvent::Failed => return Err(provider_failure()),
            CodexEvent::ThreadStarted { .. }
            | CodexEvent::ItemStarted { .. }
            | CodexEvent::ItemCompleted { .. }
            | CodexEvent::Other => {}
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

fn codex_events(stdout: &str) -> impl Iterator<Item = Result<CodexEvent, AssistantError>> + '_ {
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

/// A stream line that did not parse, known only by where it stopped: serde's
/// message can quote the line, and the line may carry the reply.
#[derive(Debug)]
struct Unparsed {
    column: usize,
}

/// What one line of the stream says the assistant moved on to, if anything.
/// A line that is not an event is an error for the caller to log.
fn step(cli: &Cli, line: &str) -> Result<Option<Step>, Unparsed> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    match cli {
        Cli::Claude => claude_step(line),
        Cli::Codex(_) => codex_step(line),
        Cli::Antigravity(_) => antigravity::step(line),
    }
    .map_err(|error| Unparsed {
        column: error.column(),
    })
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClaudeLine {
    #[serde(rename = "assistant")]
    Assistant { message: ClaudeMessage },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    #[serde(default)]
    content: Vec<ClaudeBlock>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClaudeBlock {
    #[serde(rename = "thinking")]
    Thinking,
    #[serde(rename = "tool_use")]
    ToolUse {
        name: String,
        #[serde(default)]
        input: ClaudeToolInput,
    },
    #[serde(other)]
    Other,
}

#[derive(Default, Deserialize)]
struct ClaudeToolInput {
    #[serde(default)]
    skill: String,
}

fn claude_step(line: &str) -> Result<Option<Step>, serde_json::Error> {
    let ClaudeLine::Assistant { message } = serde_json::from_str(line)? else {
        return Ok(None);
    };
    Ok(message.content.into_iter().find_map(|block| match block {
        ClaudeBlock::Thinking => Some(Step::Thinking),
        ClaudeBlock::ToolUse { name, input } => match name.as_str() {
            "Read" | "Glob" => Some(Step::Reading),
            "Grep" => Some(Step::Searching),
            "Skill" => Some(Step::skill(&input.skill)),
            // `--tools` bounds what can appear; a new name is not news.
            _ => None,
        },
        ClaudeBlock::Other => None,
    }))
}

fn codex_step(line: &str) -> Result<Option<Step>, serde_json::Error> {
    let CodexEvent::ItemStarted { item } = serde_json::from_str(line)? else {
        return Ok(None);
    };
    Ok(match item {
        CodexItem::Reasoning => Some(Step::Thinking),
        CodexItem::CommandExecution | CodexItem::McpToolCall => Some(Step::Running),
        CodexItem::WebSearch => Some(Step::Searching),
        CodexItem::AgentMessage { .. } | CodexItem::Other => None,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;

    use super::*;
    use crate::chat::cli_child::testing::{
        PATIENCE, detach_a_pipe_holder, fake_executable, stop_the_pipe_holder,
    };

    const TEST_CODEX: Cli = Cli::Codex(PathBuf::new());
    const TEST_AGY: Cli = Cli::Antigravity(PathBuf::new());

    #[test]
    fn each_command_line_app_names_the_status_command_its_check_runs() {
        for &id in AssistantId::ALL {
            let dir = Path::new("/test");
            let Some(assistant) = CliAssistant::for_id(id, dir, dir) else {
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
                    assistant.cli.status_args().join(" ")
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
            .filter_map(|&id| CliAssistant::for_id(id, directory.path(), directory.path()))
        {
            let result = assistant.with_binary(binary.clone()).models(&cancel);
            assert!(
                matches!(result, Err(AssistantError::Missing { binary: path }) if path == binary)
            );
        }
    }

    fn status_cli(directory: &Path, cli: &Cli, body: &str) -> PathBuf {
        let name = format!("status-{}", directory.read_dir().unwrap().count());
        let args = cli.status_args().join(" ");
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
            (Cli::Claude, claude_says("secret", "secret", 0), "ready"),
            (
                Cli::Claude,
                claude_says(&format!("\n{SIGNED_OUT}\n\n"), "\n", 1),
                "signed out",
            ),
            (
                Cli::Claude,
                r#"printf '{"loggedIn":false,"authMethod":"none","apiProvider":"\377"}'; exit 1"#
                    .to_owned(),
                "unchecked",
            ),
            (
                Cli::Claude,
                claude_says(r#"{"loggedIn":true,"authMethod":"none"}"#, "", 1),
                "unchecked",
            ),
            (
                Cli::Claude,
                claude_says(r#"{"loggedIn":false,"authMethod":"secret"}"#, "", 1),
                "unchecked",
            ),
            (
                Cli::Claude,
                claude_says(
                    r#"{"loggedIn":false,"loggedIn":true,"authMethod":"none"}"#,
                    "",
                    1,
                ),
                "unchecked",
            ),
            (
                Cli::Claude,
                claude_says(r#"[false,"none"]"#, "", 1),
                "unchecked",
            ),
            (
                Cli::Claude,
                claude_says(SIGNED_OUT, "secret: keychain unreadable", 1),
                "unchecked",
            ),
            (Cli::Claude, claude_says(SIGNED_OUT, "", 2), "unchecked"),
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
            (
                Cli::Antigravity(directory.path().into()),
                "echo 'Signed in as secret'; exit 0".to_owned(),
                "ready",
            ),
        ];
        for (cli, body, expected) in cases {
            let status = cli.check_ready(&status_cli(directory.path(), &cli, &body), &never);

            let found = match &status {
                AssistantStatus::Ready => "ready",
                AssistantStatus::SignedOut { fix } => {
                    assert_eq!(*fix, cli.sign_in_fix());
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
            Cli::Claude.check_ready(&missing, &never),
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
        let command = command_with(&claude, environment, Cli::Claude.extra_variable());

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
            (Cli::Claude, "claude", "auth login"),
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

            let signed_in = CliAssistant { binary, cli }.sign_in(
                SignInMethod::Browser,
                &CancelToken::never(),
                &mut |_| offered += 1,
            );

            assert!(signed_in.is_ok(), "{signed_in:?}");
            assert_eq!(offered, 0);
        }
    }

    fn argv(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn session(cli: Cli, resume: Option<&str>, model_id: Option<&str>) -> CliSession {
        CliSession::new(
            cli,
            PathBuf::from("assistant"),
            SessionSpec {
                workdir: Path::new("/work"),
                model_id,
                resume,
            },
        )
    }

    #[test]
    fn each_cli_gets_only_what_it_needs_from_the_environment() {
        let receives = |cli: Cli, name: &str| {
            let env = [(OsString::from(name), OsString::from("value"))];
            let command = command_with(Path::new(cli.binary_name()), env, cli.extra_variable());
            command
                .get_envs()
                .any(|(key, value)| key == name && value.is_some())
        };
        for name in ["PATH", "HOME", "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR"] {
            assert!(receives(Cli::Claude, name), "{name}");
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
            assert!(!receives(Cli::Claude, name), "{name}");
        }
        for name in ["GITHUB_TOKEN", "ANTHROPIC_API_KEY", "AWS_SECRET_ACCESS_KEY"] {
            assert!(!receives(TEST_CODEX, name), "{name}");
            assert!(!receives(TEST_AGY, name), "{name}");
        }
    }

    #[test]
    fn claude_gets_a_model_and_a_resume_only_when_asked() {
        let fresh = argv(
            &session(Cli::Claude, None, None)
                .command(&CancelToken::never())
                .unwrap()
                .0,
        );
        assert!(!fresh.contains(&"--model".to_owned()), "{fresh:?}");
        assert!(!fresh.contains(&"--resume".to_owned()), "{fresh:?}");
        assert!(fresh.contains(&"--restricted".to_owned()), "{fresh:?}");

        let resumed = argv(
            &session(Cli::Claude, Some("s-1"), Some("opus"))
                .command(&CancelToken::never())
                .unwrap()
                .0,
        );
        assert!(resumed.ends_with(&[
            "--model".into(),
            "opus".into(),
            "--resume".into(),
            "s-1".into()
        ]));
    }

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
                binary: codex.clone(),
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
            binary: codex,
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
            binary: codex,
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
            let exec =
                codex_exec(Path::new(CODEX_BINARY), workdir.path(), None, tools, &never).unwrap();
            let args = argv(&exec);
            let settings = &args[..args.iter().position(|arg| arg == "exec").unwrap()];
            let run = |subcommand: &[&str]| {
                let mut command = TEST_CODEX.command(Path::new(CODEX_BINARY));
                command
                    .args(settings)
                    .args(subcommand)
                    .current_dir(workdir.path());
                let output =
                    run_cli(&mut command, "", |_| {}, &never, Duration::from_secs(60)).unwrap();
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
    fn provider_messages_stay_out_of_chat_and_prompt_failures() {
        let claude = r#"{"type":"result","subtype":"success","is_error":true,"result":"secret token","session_id":"abc-123"}"#;
        let failed = concat!(
            r#"{"type":"thread.started","thread_id":"t-1"}"#,
            "\n",
            r#"{"type":"turn.failed","error":{"message":"secret token"}}"#,
        );
        let error = r#"{"type":"error","message":"secret token"}"#;

        for failure in [
            parse_claude(claude).unwrap_err(),
            parse_claude_prompt(claude).unwrap_err(),
            parse_codex(failed, None).unwrap_err(),
            parse_codex_prompt(failed).unwrap_err(),
            parse_codex(error, None).unwrap_err(),
            parse_codex_prompt(error).unwrap_err(),
        ] {
            assert!(matches!(
                failure,
                AssistantError::Failed(reason) if reason == "the provider reported an error"
            ));
        }
    }

    #[test]
    fn a_claude_stream_that_ends_before_its_envelope_is_malformed() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[]},"session_id":"abc-123"}"#,
            "\n",
        );

        assert!(matches!(
            parse_claude(stdout),
            Err(AssistantError::Malformed(reason)) if reason.contains("no result")
        ));
    }

    #[test]
    fn claude_output_that_is_not_an_envelope_is_malformed() {
        assert!(matches!(
            parse_claude("Welcome to Claude"),
            Err(AssistantError::Malformed(_))
        ));
    }

    #[test]
    fn a_claude_stream_ends_with_its_envelope() {
        let stdout = concat!(
            r#"{"type":"system","subtype":"init","session_id":"abc-123"}"#,
            "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"hi","session_id":"abc-123"}"#,
            "\n",
        );

        let reply = parse_claude(stdout).expect("the stream should parse");

        assert_eq!(reply.text, "hi");
        assert_eq!(reply.session_id, "abc-123");
    }

    #[test]
    fn a_reply_in_the_wrong_shape_stays_out_of_every_parse_error() {
        let reply = "the meeting moved to Friday";
        let bare = format!("{reply:?}");
        let errors = [
            parse_claude(&bare).map(|_| ()).unwrap_err().to_string(),
            parse_claude_prompt(&bare)
                .map(|_| ())
                .unwrap_err()
                .to_string(),
            parse_codex(&bare, None)
                .map(|_| ())
                .unwrap_err()
                .to_string(),
            format!(
                "{:?}",
                step(
                    &Cli::Claude,
                    &format!(r#"{{"type":"assistant","message":{{"content":{bare}}}}}"#),
                )
                .unwrap_err()
            ),
            format!(
                "{:?}",
                step(
                    &TEST_CODEX,
                    &format!(r#"{{"type":"item.started","item":{bare}}}"#),
                )
                .unwrap_err()
            ),
        ];
        for error in errors {
            assert!(!error.contains("Friday"), "{error}");
        }
    }

    #[test]
    fn claude_lines_map_to_steps_by_tool() {
        let assistant =
            |block: &str| format!(r#"{{"type":"assistant","message":{{"content":[{block}]}}}}"#);
        let cases = [
            (
                assistant(r#"{"type":"thinking","thinking":"hm"}"#),
                Some(Step::Thinking),
            ),
            (
                assistant(
                    r#"{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"a.rs"}}"#,
                ),
                Some(Step::Reading),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t2","name":"Glob","input":{}}"#),
                Some(Step::Reading),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t3","name":"Grep","input":{}}"#),
                Some(Step::Searching),
            ),
            (
                assistant(
                    r#"{"type":"tool_use","id":"t4","name":"Skill","input":{"skill":"pair"}}"#,
                ),
                Some(Step::Skill("pair".to_owned())),
            ),
            (
                assistant(r#"{"type":"tool_use","id":"t5","name":"WebFetch","input":{}}"#),
                None,
            ),
            (assistant(r#"{"type":"text","text":"the reply"}"#), None),
            (r#"{"type":"system","subtype":"init"}"#.to_owned(), None),
            (
                r#"{"type":"result","is_error":false,"result":"x","session_id":"s"}"#.to_owned(),
                None,
            ),
            (String::new(), None),
        ];
        for (line, expected) in cases {
            assert_eq!(step(&Cli::Claude, &line).expect("json"), expected, "{line}");
        }
        assert!(step(&Cli::Claude, "not json").is_err());
    }

    #[test]
    fn codex_lines_map_to_steps_by_item() {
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
            assert_eq!(step(&TEST_CODEX, line).expect("json"), expected, "{line}");
        }
        assert!(step(&TEST_CODEX, "{").is_err());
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

        let reply = parse_codex(stdout, None).expect("the events should parse");

        assert_eq!(reply.text, "hi");
        assert_eq!(reply.session_id, "t-1");
    }

    #[test]
    fn a_resumed_codex_thread_keeps_its_id_when_no_event_names_one() {
        let stdout = r#"{"type":"item.completed","item":{"type":"agent_message","text":"again"}}"#;

        let reply = parse_codex(stdout, Some("t-9")).expect("the events should parse");

        assert_eq!(reply.session_id, "t-9");
    }

    #[test]
    fn malformed_codex_output_is_not_quoted_back() {
        let stdout = "the user's secret reply\n";

        match parse_codex(stdout, None).expect_err("prose is not an event") {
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
            parse_codex(stdout, None),
            Err(AssistantError::Malformed(_))
        ));
    }

    #[test]
    fn prompt_commands_forward_only_explicit_models() {
        for model_id in [None, Some("provider/model:revision")] {
            let commands = [
                claude_prompt_command(Path::new("claude"), Path::new("/run"), model_id),
                codex_prompt_command(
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

    #[test]
    fn a_claude_prompt_run_has_no_tools_session_or_settings() {
        let args = argv(&claude_prompt_command(
            Path::new("claude"),
            Path::new("/run"),
            None,
        ));

        for expected in [
            ["--output-format", "json"],
            ["--json-schema", prompt_run::SCHEMA],
            ["--tools", ""],
        ] {
            assert!(args.windows(2).any(|pair| pair == expected), "{args:?}");
        }
        for flag in [
            "--no-session-persistence",
            "--restricted",
            "--strict-mcp-config",
        ] {
            assert!(args.contains(&flag.to_owned()), "{args:?}");
        }
        assert!(!args.contains(&"--resume".to_owned()), "{args:?}");
    }

    #[test]
    fn a_claude_prompt_run_reads_the_structured_output() {
        let stdout = r#"{"type":"result","subtype":"success","is_error":false,"result":"{\"text\":\"ignored\"}","structured_output":{"text":"Send it by Friday."},"session_id":"s"}"#;

        assert_eq!(
            parse_claude_prompt(stdout).expect("text"),
            "Send it by Friday."
        );
    }

    #[test]
    fn a_claude_prompt_run_without_an_answer_fails() {
        for stdout in [
            r#"{"type":"result","is_error":false,"result":"Sure! Here it is."}"#,
            r#"{"type":"result","is_error":false,"structured_output":{"text":"ok","extra":1}}"#,
            r#"{"type":"system"}"#,
            "",
        ] {
            assert!(
                matches!(
                    parse_claude_prompt(stdout),
                    Err(AssistantError::Malformed(_))
                ),
                "{stdout}"
            );
        }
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

        assert_eq!(
            parse_codex_prompt(&stdout).expect("text"),
            "Send it by Friday."
        );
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
            parse_codex_prompt(&unfinished),
            Err(AssistantError::Malformed(_))
        ));
        assert!(matches!(
            parse_codex_prompt(&failed),
            Err(AssistantError::Failed(reason)) if !reason.contains("secret")
        ));
        assert!(matches!(
            parse_codex_prompt(&prose),
            Err(AssistantError::Malformed(_))
        ));
    }
}
