//! Assistants backed by one non-interactive CLI run per turn. The CLI keeps
//! the chat on disk. The session keeps only the id that continues it.
//!
//! Every run is limited to its [`Tools`]. No CLI runs hooks or starts
//! MCP servers, the user's or the checkout's: a turn may land in a repo
//! nobody has vetted, and an MCP server runs outside the sandbox. Codex
//! keeps the rest of the user's config, so its provider, endpoints and
//! credential store still apply.
//!
//! Claude and Antigravity chats get personal skill instructions without tool grants.
//! Codex chat reads AGENTS.md from the user's Codex home and the checkout.
//! A Codex prompt run keeps the AGENTS.md files out.

pub(super) mod antigravity;
pub(super) mod claude;
pub(super) mod codex;
mod skills;

use std::borrow::Cow;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_settings::config::AssistantId;

use super::cli_child::{self, Capture, CliError, Exited, Input};
use super::process::{LineListener, Output, run_cli};
use super::prompt_run::{PromptAnswer, PromptRun};
use super::sign_in::{self, SIGN_IN_TIMEOUT};
use super::{
    Assistant, AssistantError, AssistantKind, AssistantModel, AssistantStatus, BrowserOpener,
    CommandLineApp, Session, SessionSpec, SignInError, SignInMethod, SignInProgress, Step,
    StepSink, TerminalSignIn,
};

// What a CLI needs to find its config, sign in, and reach its API. Anything
// else in the daemon's environment, such as an unrelated token, stays out.
// Claude finds its Keychain login through `USER`.
const SHARED_VARIABLES: &[&str] = &["PATH", "HOME", "USER", "TMPDIR"];

const READY_CHECK_TIMEOUT: Duration = Duration::from_secs(2);

/// What a CLI run may use besides the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tools {
    Off,
    /// Reading files and loading a skill.
    Reading,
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

pub(super) struct Program {
    pub(super) kind: AssistantKind,
    binary: &'static str,
    login: Login,
    status_args: &'static [&'static str],
    sign_in_fix: &'static str,
    signed_out: fn(&[u8], &[u8]) -> bool,
    extra_variable: fn(&str) -> bool,
}

enum Login {
    Browser(&'static [&'static str]),
    Codex,
}

impl Program {
    fn command(&self, binary: &Path) -> Command {
        self.command_with(binary, std::env::vars_os())
    }

    fn command_with(
        &self,
        binary: &Path,
        environment: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Command {
        let mut command = Command::new(binary);
        command
            .env_clear()
            .envs(environment.into_iter().filter(|(name, _)| {
                name.to_str().is_some_and(|name| {
                    SHARED_VARIABLES.contains(&name) || (self.extra_variable)(name)
                })
            }));
        command
    }
}

#[derive(Clone)]
pub struct CliAssistant {
    binary: Cow<'static, Path>,
    cli: Cli,
}

#[derive(Clone, Default)]
pub struct CliConfig {
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Skill {
    name: String,
    invocation: Invocation,
    profile: Option<String>,
}

#[derive(Debug)]
enum Invocation {
    Claude,
    Codex(PathBuf),
    Antigravity,
}

impl Skill {
    pub fn with_profile(mut self, profile: Option<String>) -> Self {
        self.profile = profile;
        self
    }

    fn prompt(&self, text: &str) -> String {
        let name = &self.name;
        let mut prompt = match &self.invocation {
            Invocation::Claude => return format!("/aria:{name} {text}"),
            Invocation::Codex(path) => format!("[${name}]({}) ", path.display()),
            Invocation::Antigravity => format!("Use the Aria guide {name}.md.\n\n"),
        };
        if let Some(profile) = &self.profile {
            prompt.push_str(profile);
            prompt.push_str("\n\n");
        }
        prompt.push_str(text);
        prompt
    }
}

impl CliAssistant {
    pub fn for_id(id: AssistantId, home: &Path, config: &CliConfig) -> Option<Self> {
        let cli = match id {
            AssistantId::ClaudeCode => Cli::Claude {
                home: home.into(),
                config: config.claude_config_dir.clone(),
            },
            AssistantId::Codex => Cli::Codex {
                codex_home: config
                    .codex_home
                    .clone()
                    .unwrap_or_else(|| home.join(".codex")),
                user_home: home.into(),
            },
            AssistantId::Antigravity => Cli::Antigravity(home.into()),
            AssistantId::LocalModel => return None,
        };
        Some(Self {
            binary: Cow::Borrowed(Path::new(cli.program().binary)),
            cli,
        })
    }

    pub fn is_skill_name(name: &str) -> bool {
        skills::valid_name(name)
    }

    pub fn skill_names<E: From<AssistantError>>(
        &self,
        workdir: impl FnOnce() -> Result<PathBuf, E>,
        cancel: &CancelToken,
    ) -> Result<Vec<String>, E> {
        if cancel.is_cancelled() {
            return Err(AssistantError::Cancelled.into());
        }
        let mut names = match &self.cli {
            Cli::Claude { home, config } => {
                claude::skills::names(home, config.as_deref(), &workdir()?, cancel)?
            }
            Cli::Codex {
                codex_home,
                user_home,
            } => codex::skills::catalog(codex_home, user_home, cancel)?
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
            Cli::Antigravity(home) => antigravity::skills::names(home, cancel)?,
        };
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    pub fn skill(
        &self,
        name: String,
        workdir: &Path,
        cancel: &CancelToken,
    ) -> Result<Option<Skill>, AssistantError> {
        let invocation = match &self.cli {
            Cli::Claude { home, config } => {
                claude::skills::names(home, config.as_deref(), workdir, cancel)?
                    .contains(&name)
                    .then_some(Invocation::Claude)
            }
            Cli::Codex {
                codex_home,
                user_home,
            } => codex::skills::catalog(codex_home, user_home, cancel)?
                .into_iter()
                .find(|(candidate, _)| *candidate == name)
                .map(|(_, path)| Invocation::Codex(path)),
            Cli::Antigravity(home) => antigravity::skills::names(home, cancel)?
                .contains(&name)
                .then_some(Invocation::Antigravity),
        };
        Ok(invocation.map(|invocation| Skill {
            name,
            invocation,
            profile: None,
        }))
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn with_binary(mut self, binary: PathBuf) -> Self {
        self.binary = Cow::Owned(binary);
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
        match self.cli.program().login {
            Login::Browser(args) => {
                sign_in::browser::sign_in(command, args, method, SIGN_IN_TIMEOUT, cancel)
            }
            Login::Codex => {
                sign_in::codex::sign_in(command, method, SIGN_IN_TIMEOUT, cancel, progress)
            }
        }
    }

    fn models(&self, cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError> {
        let command = self.cli.account_command(&self.binary)?;
        match self.cli {
            Cli::Claude { .. } => claude::models(command, cancel),
            Cli::Codex { .. } => codex::models(command, cancel),
            Cli::Antigravity(_) => antigravity::models(command, cancel),
        }
    }

    fn check_ready(&self, cancel: &CancelToken) -> AssistantStatus {
        self.cli.check_ready(&self.binary, cancel)
    }

    fn open(&self, spec: SessionSpec<'_>) -> Self::Session {
        CliSession {
            assistant: self.clone(),
            workdir: spec.workdir.to_path_buf(),
            model_id: spec.model_id.map(str::to_owned),
            resume: spec.resume.map(str::to_owned),
            skill: spec.skill,
        }
    }

    fn run_prompt(
        &self,
        request: &PromptRun<'_>,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<PromptAnswer, AssistantError> {
        let directory = run_directory("aria-prompt-")?;
        let run = Run::new(request.prompt(), cancel, timeout);
        let path = directory.path();
        let (model, shape) = (request.model_id, request.shape);
        match &self.cli {
            Cli::Claude { .. } => run.execute(
                claude::prompt_command(&self.binary, path, model, shape),
                None,
                |output| claude::parse_prompt(&output.stdout, shape),
            ),
            Cli::Codex { codex_home, .. } => run.execute(
                codex::prompt_command(&self.binary, path, codex_home, (model, shape), cancel)?,
                None,
                |output| codex::parse_prompt(&output.stdout, shape),
            ),
            Cli::Antigravity(home) => {
                antigravity::run_prompt(run, &self.binary, home, path, (model, shape))
            }
        }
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

/// Fixed, since the CLI's own output may hold account details.
const UNFAMILIAR_STATUS: &str = "its status check gave an answer Aria doesn’t recognize";
const UNREADABLE_STATUS: &str = "its status check couldn’t be read";
#[derive(Clone, Debug)]
enum Cli {
    Claude {
        home: PathBuf,
        config: Option<PathBuf>,
    },
    Codex {
        codex_home: PathBuf,
        user_home: PathBuf,
    },
    Antigravity(PathBuf),
}

impl Cli {
    fn program(&self) -> &'static Program {
        match self {
            Self::Claude { .. } => &claude::PROGRAM,
            Self::Codex { .. } => &codex::PROGRAM,
            Self::Antigravity(_) => &antigravity::PROGRAM,
        }
    }

    fn account_command(&self, binary: &Path) -> Result<Command, AssistantError> {
        let mut command = self.program().command(binary);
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
            .args(self.program().status_args)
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
            (true, Some(1)) if (self.program().signed_out)(&exited.stdout, &exited.stderr) => {
                AssistantStatus::SignedOut {
                    fix: self.program().sign_in_fix,
                }
            }
            _ => AssistantStatus::Unchecked(AssistantError::Failed(UNFAMILIAR_STATUS.to_owned())),
        }
    }
}

/// A chat carried by one CLI run per turn. Only `resume` connects the
/// runs.
pub struct CliSession {
    assistant: CliAssistant,
    workdir: PathBuf,
    model_id: Option<String>,
    resume: Option<String>,
    skill: Option<Skill>,
}

impl Session for CliSession {
    fn prompt(
        &mut self,
        text: &str,
        steps: &mut dyn StepSink,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<String, AssistantError> {
        let CliAssistant { cli, binary } = &self.assistant;
        let skill = self.skill.take();
        let input = match &skill {
            Some(skill) => Cow::Owned(skill.prompt(text)),
            None => Cow::Borrowed(text),
        };
        let run = Run::new(input, cancel, timeout);
        let resume = self.resume.as_deref();
        let spec = SessionSpec {
            workdir: &self.workdir,
            model_id: self.model_id.as_deref(),
            resume,
            skill,
        };
        let reply = match cli {
            Cli::Claude { home, config } => {
                claude::run_chat(run, binary, home, config.as_deref(), spec, steps)
            }
            Cli::Codex { codex_home, .. } => run.execute(
                codex::chat_command(binary, spec, cancel)?,
                Some(&mut progress(&codex::PROGRAM, steps, |line| {
                    codex::step(line, codex_home)
                })),
                |output| codex::parse_chat(&output.stdout, resume),
            ),
            Cli::Antigravity(home) => antigravity::run_chat(run, binary, home, spec, steps),
        }?;
        self.resume = Some(reply.session_id);
        Ok(reply.text)
    }

    fn resume_id(&self) -> Option<&str> {
        self.resume.as_deref()
    }
}

struct Run<'a> {
    input: Cow<'a, str>,
    cancel: &'a CancelToken,
    timeout: Duration,
    preparation: Duration,
}

impl<'a> Run<'a> {
    fn new(input: impl Into<Cow<'a, str>>, cancel: &'a CancelToken, timeout: Duration) -> Self {
        Self {
            input: input.into(),
            cancel,
            timeout,
            preparation: Duration::ZERO,
        }
    }

    fn prepare<T>(
        &mut self,
        prepare: impl FnOnce(Duration, &CancelToken) -> Result<T, AssistantError>,
    ) -> Result<T, AssistantError> {
        let started = Instant::now();
        let prepared = prepare(self.timeout, self.cancel);
        if self.cancel.is_cancelled() {
            return Err(AssistantError::Cancelled);
        }
        self.preparation = started.elapsed();
        prepared
    }

    fn execute<T>(
        self,
        mut command: Command,
        on_line: Option<LineListener<'_>>,
        parse: impl FnOnce(&Output) -> Result<T, AssistantError>,
    ) -> Result<T, AssistantError> {
        let remaining = self
            .timeout
            .checked_sub(self.preparation)
            .ok_or(AssistantError::Timeout(self.timeout))?;
        let output = run_cli(&mut command, &self.input, on_line, self.cancel, remaining).map_err(
            |error| match error {
                AssistantError::Timeout(_) => AssistantError::Timeout(self.timeout),
                other => other,
            },
        )?;
        output.reply(parse(&output))
    }
}

fn progress<'a>(
    program: &'static Program,
    steps: &'a mut dyn StepSink,
    decode: impl Fn(&str) -> Result<Option<Step>, serde_json::Error> + Send + 'a,
) -> impl FnMut(&str) + Send + 'a {
    let mut warned = false;
    move |line| match step(&decode, line) {
        Ok(Some(step)) => steps.step(step),
        // A format change warrants one warning per chat turn, not a failed chat.
        Err(Unparsed { column }) if !warned => {
            warned = true;
            tracing::warn!(
                assistant = program.binary,
                column,
                "an assistant line was not understood"
            );
        }
        Ok(None) | Err(_) => {}
    }
}

#[derive(Debug)]
struct Reply {
    text: String,
    session_id: String,
}

fn provider_failure() -> AssistantError {
    AssistantError::Failed("the provider reported an error".to_owned())
}

/// A stream line that did not parse, known only by where it stopped: serde's
/// message can quote the line, and the line may carry the reply.
#[derive(Debug)]
struct Unparsed {
    column: usize,
}

/// What one line of the stream says the assistant moved on to, if anything.
/// A line that is not an event is an error for the caller to log.
fn step(
    decode: impl FnOnce(&str) -> Result<Option<Step>, serde_json::Error>,
    line: &str,
) -> Result<Option<Step>, Unparsed> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    decode(line).map_err(|error| Unparsed {
        column: error.column(),
    })
}

#[cfg(test)]
mod tests;
