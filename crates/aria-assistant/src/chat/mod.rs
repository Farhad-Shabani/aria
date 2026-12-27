//! Domain types for talking to coding assistants.
//!
//! The daemon owns chats keyed by assistant and name. Each ask
//! gets a [`Ticket`]. Its reply arrives through [`ChatStage`] events.
//! A [`Step`] describes the assistant's activity while the ask is running.

mod config;
pub use config::ChatConfig;
mod assistants;
mod cli_child;
mod folders;
mod local;
mod models;
pub use models::{AssistantModel, ModelGroup, ModelSource};
mod process;
mod projects;
mod prompt_run;
mod sessions;
mod sign_in;
pub use sign_in::{SignInError, SignInMethod, SignInProgress, validate_offer};
mod subscribers;

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_kit::primitives::process::RunError;
use serde::{Deserialize, Serialize};

use aria_platform::delivery::OutputMode;
use aria_primitives::error_chain;
use aria_settings::config::AssistantId;
use aria_settings::event::EventEmitter;
use aria_settings::rpc::RpcErrorCode;
use aria_settings::{ChatKey, ChatName, PromptKind, Quote};

pub(crate) use assistants::claude::extract_with_claude;
pub use assistants::{CliAssistant, CliConfig, Skill};
pub use folders::{AboutTranscript, ChatFolders, RenameError, StartError};
pub use local::{
    Ask, FoundModelServer, LocalAssistant, LocalSession, Recalled, SessionHistory,
    find_model_servers, local_model_group,
};
pub use projects::{Ambiguous, DiscoverError, Focus, Mention, Project, Projects, ProjectsError};
pub use prompt_run::{
    AnswerShape, Instructions, InstructionsError, InstructionsTextError, PromptAnswer, PromptRun,
    read_instructions,
};
pub use sessions::{RecordError, SessionStore};
pub use subscribers::ChatSubscribers;

pub const EVENT_THREAD: &str = "aria-chat-events";

/// Names one ask for as long as the daemon that took it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ticket(pub u64);

impl fmt::Display for Ticket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{}", self.0)
    }
}

/// Reads a ticket the way it prints, with or without the `#`.
impl FromStr for Ticket {
    type Err = std::num::ParseIntError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.strip_prefix('#').unwrap_or(text).parse().map(Self)
    }
}

/// An ask still running or waiting its turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingAsk {
    pub ticket: Ticket,
    pub text: String,
    pub running: bool,
}

/// An ask as a client sends it. The daemon resolves its chat into a
/// [`ChatRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskCall {
    pub text: String,
    pub chat: ChatChoice,
    pub assistant_id: AssistantId,
    /// A model ID the assistant's CLI accepts; `None` uses the shared setting.
    pub model_id: Option<String>,
    pub output_mode: Option<OutputMode>,
    pub own_voice: bool,
    pub tap_cancels: bool,
}

/// Which chat an ask continues, and the folder it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatChoice {
    /// The folder's own chat. `new_session` starts a new assistant
    /// session behind it.
    Folder {
        workdir: PathBuf,
        new_session: bool,
    },
    /// A chat the client names. `new_session` starts a new assistant
    /// session behind it, under the same name. A known
    /// chat runs in its own folder, so `workdir` only seeds one the
    /// daemon has no folder for.
    Named {
        name: ChatName,
        workdir: Option<PathBuf>,
        new_session: bool,
    },
    /// A chat in `workdir` that the daemon names, after `quote` when it
    /// has one. Each ask in it reads `quote` until one gets a reply.
    Start {
        workdir: PathBuf,
        quote: Option<Quoted>,
    },
    Guided {
        workdir: PathBuf,
        guide: ChatGuide,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatGuide {
    Prompt(aria_settings::PromptId),
    Skill(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRequest {
    pub text: String,
    pub workdir: PathBuf,
    pub assistant_id: AssistantId,
    /// A model ID the assistant's CLI accepts; `None` uses the shared setting.
    pub model_id: Option<String>,
    /// The chat to continue. `None` continues the folder's own chat.
    pub name: Option<ChatName>,
    /// Start a new assistant session rather than resume the last one. A
    /// named chat keeps its name.
    pub new_session: bool,
    /// Deliver the reply like dictated text instead of only announcing it.
    pub output_mode: Option<OutputMode>,
    /// The daemon's own-voice gate judged the recording this came from as
    /// the owner's. Typed text, and a recording nothing judged, are not.
    pub own_voice: bool,
    /// A tap of the Aria key cancels this run while it is in flight.
    pub tap_cancels: bool,
}

/// Text a chat starts from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quoted {
    pub text: Quote,
    /// The history entry it comes from.
    pub entry: Option<u64>,
}

/// An ask's question as the assistant reads it: the quote first, framed, so
/// the question that follows reads as being about it.
pub fn quoted(quote: Option<&Quote>, question: &str) -> String {
    match quote {
        Some(quote) => format!("<quote>\n{}\n</quote>\n\n{question}", quote.as_str()),
        None => question.to_owned(),
    }
}

impl ChatRequest {
    pub fn from_config(
        text: String,
        assistant_id: AssistantId,
        config: ChatConfig,
    ) -> Result<Self, ChatRequestError> {
        let workdir = match config.workdir {
            Some(workdir) => workdir,
            None => std::env::current_dir().map_err(ChatRequestError::CurrentDir)?,
        };
        Ok(Self {
            text,
            workdir,
            assistant_id,
            model_id: None,
            name: None,
            new_session: false,
            output_mode: None,
            own_voice: false,
            tap_cancels: false,
        })
    }

    pub fn in_project(self, project: &Project) -> Self {
        Self {
            workdir: project.path.clone(),
            ..self
        }
    }

    pub fn key(&self) -> SessionKey {
        match self.chat() {
            Some(chat) => SessionKey::named(&chat),
            None => SessionKey::folder(self.assistant_id, &self.workdir),
        }
    }

    /// The named chat the ask continues. `None` means the folder's own chat.
    pub fn chat(&self) -> Option<ChatKey> {
        self.name.clone().map(|name| ChatKey {
            assistant_id: self.assistant_id,
            name,
        })
    }

    /// The key memory files each turn under: the assistant and directory,
    /// whichever chat the ask continues. Consolidation then runs once per
    /// directory.
    pub fn memory_session(&self) -> SessionKey {
        SessionKey::folder(self.assistant_id, &self.workdir)
    }
}

/// How a session is addressed: its assistant and its name, which is the
/// directory unless the request names one. Turns on one key run one after
/// another; different keys run side by side.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionKey {
    pub(crate) assistant_id: String,
    pub(crate) name: String,
}

impl SessionKey {
    /// The folder's own chat.
    pub fn folder(assistant_id: AssistantId, workdir: &Path) -> Self {
        Self {
            assistant_id: assistant_id.name().to_owned(),
            name: workdir.to_string_lossy().into_owned(),
        }
    }

    pub fn named(chat: &ChatKey) -> Self {
        Self {
            assistant_id: chat.assistant_id.name().to_owned(),
            name: chat.name.as_str().to_owned(),
        }
    }
}

impl std::fmt::Display for SessionKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.assistant_id, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptInput {
    Text(String),
    /// A history entry by id. The run's reply is saved under that entry.
    Entry(u64),
}

/// Which instructions a prompt call runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptChoice {
    Stored(aria_settings::PromptId),
    /// Instructions written for this run alone, run as compose.
    OneOff(Instructions),
    /// The one Aria writes after a call.
    BuiltInNote,
}

/// Where a resolved prompt's instructions come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptInstructions {
    /// A stored prompt's Markdown, read when the run starts.
    File(PathBuf),
    OneOff(Instructions),
    /// Aria's own note, which also titles what it is about.
    Note(Instructions),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptCall {
    pub input: PromptInput,
    pub prompt: PromptChoice,
    /// The app in front when the chord was pressed, the only one the result
    /// may be typed into. None when the caller could not tell.
    pub application: Option<aria_settings::ApplicationId>,
    /// A tap of the Aria key cancels this run while it is in flight.
    pub tap_cancels: bool,
    /// A bare Escape cancels this run while it is in flight.
    pub escape_cancels: bool,
    /// How to type the result. `None` types nothing: the result arrives only
    /// in the reply.
    pub output_mode: Option<OutputMode>,
}

/// Text to type that the caller already has, such as a result it showed
/// before choosing to type it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliverCall {
    pub text: String,
    /// The only app the text may be typed into. None types into the app in
    /// front.
    pub application: Option<aria_settings::ApplicationId>,
    pub output_mode: OutputMode,
}

/// A prompt call resolved against the stored prompt and the configured
/// assistant. One fresh assistant run, outside any chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRequest {
    pub text: String,
    /// The prompt's name, stored with the saved result.
    pub name: String,
    pub kind: PromptKind,
    pub instructions: PromptInstructions,
    pub assistant_id: AssistantId,
    pub model_id: Option<String>,
    pub application: Option<aria_settings::ApplicationId>,
    pub tap_cancels: bool,
    pub escape_cancels: bool,
    pub output_mode: Option<OutputMode>,
}

#[derive(Debug, thiserror::Error)]
pub enum ChatRequestError {
    #[error("failed to read the working directory")]
    CurrentDir(#[source] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatStage {
    pub ticket: Ticket,
    pub assistant_id: AssistantId,
    pub kind: ChatStageKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatStageKind {
    Working(Step),
    Replied(ChatReply),
    Failed {
        code: RpcErrorCode,
        message: String,
        history_entry_id: Option<u64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    Thinking,
    Reading,
    Searching,
    Running,
    Skill(String),
    /// A step this build does not know; a newer daemon sent it.
    Unknown(i32),
}

/// Longer than any skill name; the rest of a runaway one is dropped.
const MAX_SKILL_NAME_CHARS: usize = 64;

impl Step {
    /// A skill named by the assistant, and so by whatever it read. Control
    /// characters would reach a terminal as-is, so they do not survive.
    pub fn skill(name: &str) -> Self {
        Self::Skill(
            name.chars()
                .filter(|character| !character.is_control())
                .take(MAX_SKILL_NAME_CHARS)
                .collect(),
        )
    }

    /// The one spelling of a step's kind; `Display` adds what it carries.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Thinking => "thinking",
            Self::Reading => "reading",
            Self::Searching => "searching",
            Self::Running => "running",
            Self::Skill(..) => "skill",
            Self::Unknown(..) => "unknown",
        }
    }
}

impl fmt::Display for Step {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Skill(name) => write!(formatter, "skill: {name}"),
            Self::Unknown(code) => write!(formatter, "unknown ({code})"),
            step => formatter.write_str(step.label()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatReply {
    pub text: String,
    /// Set when delivery was asked for and failed. The reply still
    /// came back, so a listener can show it instead.
    pub delivery_error: Option<RpcErrorCode>,
    /// The reply went to the clipboard instead of being typed.
    pub copied: bool,
    /// The history entry the ask was saved as. `None` when history is off,
    /// the save failed, or the run was a prompt run.
    pub history_entry_id: Option<u64>,
}

pub type ChatEventEmitter = EventEmitter<ChatStage>;

pub struct SessionSpec<'a> {
    pub workdir: &'a Path,
    pub model_id: Option<&'a str>,
    pub resume: Option<&'a str>,
    pub skill: Option<Skill>,
}

/// A new assistant also needs steps no compiler error points to: its ID in
/// `AssistantId::ALL`, its name in the Settings search keywords in
/// `SettingsRow.swift`, and, if it hands over a sign-in link or code, rules
/// in Swift's `SignInDestination`. Until then, Settings refuses its links.
pub trait Assistant: Send + Sync {
    type Session: Session;

    fn models(&self, cancel: &CancelToken) -> Result<Vec<AssistantModel>, AssistantError>;

    /// Whether its command is installed and signed in. Spends no tokens.
    fn check_ready(&self, cancel: &CancelToken) -> AssistantStatus;

    /// Skips `progress` when the app opens its own browser. Offers must pass
    /// [`validate_offer`]; assistants without sign-in return
    /// `SignInError::Unsupported`.
    fn sign_in(
        &self,
        method: SignInMethod,
        cancel: &CancelToken,
        progress: &mut dyn FnMut(SignInProgress),
    ) -> Result<(), SignInError>;

    fn open(&self, spec: SessionSpec<'_>) -> Self::Session;

    /// One run outside any chat or project, with no tools: the
    /// answer, or why there is none.
    fn run_prompt(
        &self,
        request: &PromptRun<'_>,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<PromptAnswer, AssistantError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum AssistantKind {
    CommandLineApp(CommandLineApp),
    ModelServer(ModelServer),
}

impl AssistantKind {
    pub fn of(assistant_id: AssistantId) -> &'static Self {
        match assistant_id {
            AssistantId::ClaudeCode => &assistants::claude::PROGRAM.kind,
            AssistantId::Codex => &assistants::codex::PROGRAM.kind,
            AssistantId::Antigravity => &assistants::antigravity::PROGRAM.kind,
            AssistantId::LocalModel => &local::KIND,
        }
    }

    pub fn command_line_app(&self) -> Option<&CommandLineApp> {
        match self {
            Self::CommandLineApp(app) => Some(app),
            Self::ModelServer(_) => None,
        }
    }

    pub fn model_server(&self) -> Option<&ModelServer> {
        match self {
            Self::CommandLineApp(_) => None,
            Self::ModelServer(server) => Some(server),
        }
    }

    pub fn signs_in_with(&self, method: SignInMethod) -> bool {
        self.command_line_app()
            .is_some_and(|app| app.sign_in_methods.contains(&method))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ModelServer {
    pub setup_url: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CommandLineApp {
    pub install_url: &'static str,
    /// The methods [`Assistant::sign_in`] accepts. A client offers `Browser`
    /// first, and `DeviceCode` as the other way in. Empty when it can't sign
    /// in through Aria.
    pub sign_in_methods: &'static [SignInMethod],
    pub browser: BrowserOpener,
    /// Starting a sign-in cancels one of the same app open outside the
    /// daemon, such as one started in a terminal.
    pub exclusive: bool,
    /// What gives an account permission to use a device code, as a clause.
    /// `None` when a device code is not among the methods.
    pub permission: Option<&'static str>,
    pub terminal: TerminalSignIn,
    /// Prints whether it is signed in, and changes nothing.
    pub status_command: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserOpener {
    /// The app opens the browser itself and hands over no page.
    App,
    /// The daemon hands over a page for the client to open.
    Client,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TerminalSignIn {
    pub command: &'static str,
    /// `command` signs out the account in use before it signs in.
    pub replaces: bool,
}

#[derive(Debug)]
pub enum AssistantStatus {
    Ready,
    /// Its command is not on the daemon's PATH.
    NotInstalled {
        binary: PathBuf,
    },
    /// Its command runs but has no login.
    SignedOut {
        fix: &'static str,
    },
    /// The daemon started without a provider endpoint.
    NotConfigured {
        fix: &'static str,
    },
    /// The local provider's endpoint fails or doesn't answer in time.
    Unreachable {
        endpoint: String,
    },
    /// The local provider answers but doesn't list the model.
    ModelMissing {
        model: String,
    },
    /// The local provider answers, but no model is chosen.
    ModelUnset {
        fix: &'static str,
    },
    /// The check itself failed, so the status is not known.
    Unchecked(AssistantError),
}

impl AssistantStatus {
    /// What makes it ready, or why the check failed; `None` when ready.
    pub fn fix(&self) -> Option<String> {
        match self {
            Self::Ready => None,
            Self::NotInstalled { binary } => {
                Some(format!("install the `{}` command", binary.display()))
            }
            Self::SignedOut { fix } | Self::NotConfigured { fix } | Self::ModelUnset { fix } => {
                Some((*fix).to_owned())
            }
            Self::Unreachable { endpoint } => {
                Some(format!("start the model server that serves {endpoint}"))
            }
            Self::ModelMissing { model } => Some(format!(
                "load {model} into the model server, such as with ollama pull"
            )),
            Self::Unchecked(error) => Some(error_chain(error)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssistantReadiness {
    Ready,
    NotInstalled,
    SignedOut,
    NotConfigured,
    Unreachable,
    ModelMissing,
    ModelUnset,
    Unchecked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedAssistant {
    pub assistant_id: AssistantId,
    pub status: AssistantReadiness,
    pub fix: Option<String>,
}

/// One assistant session, taking one turn at a time.
pub trait Session: Send {
    /// Sends one prompt, reports its steps to `steps`, and returns the reply.
    fn prompt(
        &mut self,
        text: &str,
        steps: &mut dyn StepSink,
        cancel: &CancelToken,
        timeout: Duration,
    ) -> Result<String, AssistantError>;

    /// What continues this session next time. `None` before the
    /// first reply.
    fn resume_id(&self) -> Option<&str>;
}

/// Where a prompt's steps go while it runs.
pub trait StepSink: Send {
    /// What the assistant has moved on to. Repeats are the sink's to drop.
    fn step(&mut self, step: Step);
}

#[derive(Debug, thiserror::Error)]
pub enum AssistantError {
    #[error(
        "assistant executable {} was not found; install its command-line app",
        binary.display()
    )]
    Missing { binary: PathBuf },

    #[error("the assistant's working directory {} does not exist", .0.display())]
    NoWorkdir(PathBuf),

    #[error("the assistant could not run")]
    Run(#[source] RunError),

    #[error("failed to prepare the assistant's run directory")]
    RunDirectory(#[source] std::io::Error),

    #[error("the assistant failed: {0}")]
    Failed(String),

    #[error("the assistant could not complete the requested tool action")]
    ToolRejected,

    #[error("the selected skill is no longer available")]
    SkillUnavailable,

    #[error("the assistant could not prepare the selected skill")]
    SkillPreparation(#[source] std::io::Error),

    #[error("{} isn't signed in; {fix}", assistant.display_name())]
    SignedOut {
        assistant: AssistantId,
        fix: &'static str,
    },

    #[error("the assistant's output could not be understood: {0}")]
    Malformed(String),
    #[error("the local assistant isn't set up; {fix}")]
    NotConfigured { fix: &'static str },

    #[error("the local assistant has no model; {fix}")]
    ModelUnset { fix: &'static str },

    #[error("the model server doesn't list {model}; load it, such as with ollama pull")]
    ModelMissing { model: String },

    #[error("the local provider failed")]
    Provider(#[source] aria_provider::ProviderError),

    #[error("the assistant exceeded its deadline of {0:?}")]
    Timeout(Duration),

    #[error("the chat was cancelled")]
    Cancelled,
}

/// Where a chat goes when its caller has no working directory of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatTarget {
    pub workdir: PathBuf,
    pub assistant_id: AssistantId,
}

#[cfg(test)]
mod tests {
    use super::Ticket;

    #[test]
    fn a_ticket_reads_as_it_prints() {
        assert_eq!("7".parse::<Ticket>(), Ok(Ticket(7)));
        assert_eq!("#7".parse::<Ticket>(), Ok(Ticket(7)));
        assert!("seven".parse::<Ticket>().is_err());
        assert!("##7".parse::<Ticket>().is_err());
    }
}
