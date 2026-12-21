//! Acquisition and ownership of a usable daemon session.

use super::assembly::DaemonError;
use super::host::{DaemonFailure, DaemonLifetime, SpawnedRuntime, spawn_runtime};
use super::hosted::Hosting;
use super::shutdown::ShutdownSignal;
use crate::daemon::config::WakeWordOverride;
use crate::ipc::{
    ClientError, ConnectError, DaemonClient, DaemonEvent, EventStream, Liveness, ProbeError,
    WAKE_WORD_HEALTH_SERVICE, probe_daemon,
};
use aria_assistant::chat::{
    Ambiguous, AskCall, AssistantModel, ChatReply, ChatRequest, ChatRequestError, ChatStage,
    ChatStageKind, ChatTarget, CheckedAssistant, Focus, Mention, Project, Projects, ProjectsError,
    PromptCall, SignInMethod, SignInProgress, Ticket,
};
use aria_kit::synthesis::{SpeechText, SpeechTextError};
use aria_platform::delivery::{PlatformTextDelivery, TextDelivery};
use aria_platform::runtime::{PreparedRuntimePaths, RuntimeError};
use aria_settings::config::{AssistantId, ConfigError};
use aria_settings::rpc::RpcFailure;
use aria_settings::{ChatKey, ChatName, SettingsPatch, SettingsSnapshot, UpdateResult};
use aria_voice::dictation::{
    DictationOutcome, DictationRequest, DictationResult, DictationStage, ProjectChoice,
    RecordingId, StopMode,
};
use aria_voice::enrollment::{EnrolledSpeaker, EnrollmentRequest, EnrollmentResult};
use aria_voice::speaker::SpeakerName;
use aria_voice::speech::{SpeechOutcome, SpeechRequest};
use aria_voice::system_transcription::{SpeakerModel, SystemTranscriptionStage};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};
use tonic_health::pb::health_check_response::ServingStatus;

pub(super) const STARTUP_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(50);

pub struct DaemonSession {
    // Field order: the connection closes before an owned temporary daemon
    // drops, which stops it.
    client: DaemonClient,
    _daemon: Option<SpawnedRuntime>,
}

impl DaemonSession {
    /// Opens against the current user's daemon, starting a temporary one
    /// when none is running and the platform allows it.
    pub fn open() -> Result<Self, StartupError> {
        let paths = PreparedRuntimePaths::for_current_user().map_err(StartupError::Runtime)?;
        Self::open_at(&paths)
    }

    pub fn open_at(paths: &PreparedRuntimePaths) -> Result<Self, StartupError> {
        if !PlatformTextDelivery::OUTLIVES_PROCESS {
            return connect_to_required(paths).map(Self::existing);
        }

        // Spawn and connect alternate under one deadline: an incumbent that
        // stops accepting but still holds the socket during its teardown
        // would otherwise strand the connect-only retry loop.
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            // The process embedding this daemon owns its signals: `aria
            // dictate` stops the press on Ctrl-C, which a draining daemon
            // would cancel.
            let shutdown = ShutdownSignal::new()
                .map_err(|error| StartupError::Build(DaemonError::Shutdown(error)))?;
            match spawn_runtime(
                paths,
                DaemonLifetime::OnDemand,
                WakeWordOverride::Inherit,
                Hosting::default(),
                shutdown,
            ) {
                Ok(daemon) => return start_temporary(daemon, paths, deadline),
                Err(error) if error.is_socket_owned_elsewhere() => {}
                Err(error) => return Err(StartupError::Build(error)),
            }

            let pending = match probe_daemon(paths.socket_path()) {
                Ok(Liveness::Ready(client)) => return Ok(Self::existing(client)),
                Ok(Liveness::NotRunning(error)) => ProbeError::Connect(error),
                Ok(Liveness::Starting(error)) => ProbeError::Readiness(error),
                Err(error) => return Err(probe_error(paths, error)),
            };

            if Instant::now() >= deadline {
                return Err(gave_up(paths, pending));
            }
            thread::sleep(CONNECT_RETRY_INTERVAL);
        }
    }

    pub fn wake_word_status() -> Result<WakeWordStatus, WakeWordStatusError> {
        let paths =
            PreparedRuntimePaths::for_current_user().map_err(WakeWordStatusError::Runtime)?;
        Self::wake_word_status_at(&paths)
    }

    pub(crate) fn wake_word_status_at(
        paths: &PreparedRuntimePaths,
    ) -> Result<WakeWordStatus, WakeWordStatusError> {
        let mut client = match DaemonClient::connect(paths.socket_path()) {
            Ok(client) => client,
            Err(error) if error.is_daemon_unavailable() => return Ok(WakeWordStatus::Stopped),
            Err(error) => return Err(WakeWordStatusError::Connect(error)),
        };

        client
            .service_status(WAKE_WORD_HEALTH_SERVICE)
            .map(classify_wake_word_status)
            .map_err(WakeWordStatusError::Query)
    }

    /// Runs one press to its end. Each stage passes through `observe` on
    /// the way, so a caller can act on the recording's start and end.
    pub fn request_dictation(
        &self,
        request: DictationRequest,
        observe: impl FnMut(&DictationStage),
    ) -> Result<DictationOutcome, ClientError> {
        self.client.request_dictation(request, observe)
    }

    /// Hands the chat to the daemon. The reply arrives on the event stream,
    /// subscribed before the chat goes out so it cannot slip past.
    pub fn ask(&self, call: AskCall) -> Result<TakenAsk, ClientError> {
        let events = self.client.subscribe()?;
        let (ticket, chat) = self.client.ask(call)?;
        Ok(TakenAsk {
            ticket,
            chat,
            events,
        })
    }

    /// Hands a prompt run to the daemon. Its result arrives as a chat's
    /// reply does, on the event stream subscribed before the run goes out.
    pub fn run_prompt(&self, call: PromptCall) -> Result<TakenAsk, ClientError> {
        let events = self.client.subscribe()?;
        let ticket = self.client.run_prompt(call)?;
        Ok(TakenAsk {
            ticket,
            chat: None,
            events,
        })
    }

    /// Ends the named recording so its text comes back. False when it
    /// is not the one running.
    pub fn stop_dictation(&self, recording: RecordingId) -> Result<bool, ClientError> {
        self.client.stop_dictation(recording)
    }

    pub fn list_assistant_models(
        &self,
        assistant_id: AssistantId,
    ) -> Result<Vec<AssistantModel>, ClientError> {
        self.client.list_assistant_models(assistant_id)
    }

    /// Starts no sign-in.
    pub fn check_assistant(
        &self,
        assistant_id: AssistantId,
    ) -> Result<CheckedAssistant, ClientError> {
        self.client.check_assistant(assistant_id)
    }

    pub fn list_assistants(&self) -> Result<Vec<CheckedAssistant>, ClientError> {
        self.client.list_assistants()
    }

    /// Signs the assistant's command-line app in through the daemon and
    /// returns it as checked after. `progress` gets the validated link or
    /// code at most once, and never from an app that opens its own browser.
    pub fn sign_in(
        &self,
        assistant_id: AssistantId,
        method: SignInMethod,
        progress: impl FnMut(SignInProgress),
    ) -> Result<CheckedAssistant, ClientError> {
        self.client.sign_in(assistant_id, method, progress)
    }

    /// Where a chat goes when the caller has no working directory.
    pub fn resolve_chat_target(&self) -> Result<ChatTarget, ClientError> {
        self.client.resolve_chat_target()
    }

    /// Ends a chat, running or waiting; `false` when it was neither.
    pub fn cancel(&self, ticket: Ticket) -> Result<bool, ClientError> {
        self.client.cancel_ask(ticket)
    }

    pub fn speak(&self, request: SpeechRequest) -> Result<SpeechOutcome, ClientError> {
        self.client.request_speech(request)
    }

    /// Records one utterance and hands back what was heard. `None` when this
    /// call stopped a recording already running instead of starting one.
    pub fn transcribe(
        &self,
        stop_mode: StopMode,
        observe: impl FnMut(&DictationStage),
    ) -> Result<Option<DictationResult>, ClientError> {
        self.transcribe_in(stop_mode, ProjectChoice::Default, observe)
    }

    pub fn transcribe_in(
        &self,
        stop_mode: StopMode,
        project: ProjectChoice,
        observe: impl FnMut(&DictationStage),
    ) -> Result<Option<DictationResult>, ClientError> {
        let outcome = self.request_dictation(
            DictationRequest {
                stop_mode,
                route: aria_voice::dictation::DictationRoute::TranscriptOnly,
                project,
                inputs: aria_kit::audio::Inputs::Any,
            },
            observe,
        )?;
        Ok(match outcome {
            DictationOutcome::Completed(result) => Some(result),
            DictationOutcome::StopAccepted => None,
        })
    }

    pub fn transcribe_for_ask(
        &self,
        stop_mode: StopMode,
        project: ProjectChoice,
        observe: impl FnMut(&DictationStage),
    ) -> Result<Option<DictationResult>, RouteError> {
        let heard = self.transcribe_in(stop_mode, project, observe)?;
        if let Some(issue) = heard.as_ref().and_then(|result| result.recording_issue) {
            return Err(RouteError::IncompleteRecording(issue));
        }
        Ok(heard)
    }

    pub fn route(
        &self,
        text: String,
        clarify: Clarify,
        assistant_id: AssistantId,
    ) -> Result<Routing, RouteError> {
        let home = aria_settings::config::home_directory()?;
        let settings = aria_settings::load(&home).map_err(ConfigError::from)?;
        let config = super::config::load_chat(&settings);
        let projects = Projects::load_with(&home, &config)?;
        let request = ChatRequest::from_config(text, assistant_id, config)?;
        let project = match projects.mentioned(&request.text) {
            Mention::None => {
                let request = match projects.focused() {
                    Some(project) => request.in_project(project),
                    None => request,
                };
                return Ok(Routing::Ready {
                    request,
                    focus: None,
                });
            }
            Mention::One(project) => project,
            Mention::Several(candidates) => match self.ask_which(candidates, clarify)? {
                Some(project) => project,
                None => return Ok(Routing::Stopped),
            },
        };
        Ok(Routing::Ready {
            request: request.in_project(&project),
            focus: Some(projects.focus(project)),
        })
    }

    /// Speaks the choice and records one answer. `None` when either was
    /// stopped.
    fn ask_which(
        &self,
        candidates: Ambiguous,
        clarify: Clarify,
    ) -> Result<Option<Project>, RouteError> {
        let Clarify::Aloud { stop_mode } = clarify else {
            return Err(RouteError::Ambiguous(candidates));
        };
        let question = SpeechText::new(format!("{}?", candidates.names().join(", or ")))?;
        let spoken = self.speak(SpeechRequest {
            text: question,
            voice: None,
            rate: None,
        })?;
        if spoken == SpeechOutcome::Stopped {
            return Ok(None);
        }
        self.record_project_choice(candidates, stop_mode)
    }

    fn record_project_choice(
        &self,
        candidates: Ambiguous,
        stop_mode: StopMode,
    ) -> Result<Option<Project>, RouteError> {
        let Some(answer) = self.transcribe_for_ask(stop_mode, ProjectChoice::Default, |_| {})?
        else {
            return Ok(None);
        };
        let answer = answer.text;
        match candidates.pick(&answer) {
            Some(project) => Ok(Some(project)),
            None => Err(RouteError::Unresolved {
                heard: answer,
                candidates,
            }),
        }
    }

    /// Stops the current utterance, if any; answers whether one was running.
    pub fn stop_speaking(&self) -> Result<bool, ClientError> {
        self.client.stop_speech()
    }

    pub fn list_history(
        &self,
        query: aria_voice::history::HistoryQuery,
    ) -> Result<aria_voice::history::HistoryPage, ClientError> {
        self.client.list_history(query)
    }

    pub fn retry_history(
        &self,
        id: u64,
        options: aria_voice::history::RetryOptions,
    ) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        self.client.retry_history(id, options)
    }

    /// Reads a system transcription's transcript into the entry, up to Get's read limit.
    pub fn get_history(&self, id: u64) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        self.client.get_history(id)
    }

    /// An entry already gone counts as deleted.
    pub fn delete_history(&self, id: u64) -> Result<(), ClientError> {
        self.client.delete_history(id)
    }

    /// An entry's prompt results, newest first.
    pub fn history_thread(
        &self,
        entry_id: u64,
    ) -> Result<Vec<aria_voice::history::PromptResult>, ClientError> {
        self.client.history_thread(entry_id)
    }

    pub fn rename_history(
        &self,
        id: u64,
        title: Option<&aria_voice::history::Title>,
    ) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        self.client.rename_history(id, title)
    }

    /// One page of a chat's asks, oldest first.
    pub fn get_chat(
        &self,
        query: aria_voice::history::ChatQuery,
    ) -> Result<aria_voice::history::ChatPage, ClientError> {
        self.client.get_chat(query)
    }

    /// Answers the chat under its new name, as the daemon kept it.
    pub fn rename_chat(&self, chat: ChatKey, name: &ChatName) -> Result<ChatKey, ClientError> {
        self.client.rename_chat(chat, name)
    }

    /// Answers whether the daemon knew the chat. One already gone succeeds.
    pub fn delete_chat(&self, chat: ChatKey) -> Result<bool, ClientError> {
        self.client.delete_chat(chat)
    }

    pub fn clear_history(
        &self,
        section: Option<aria_voice::history::HistorySection>,
    ) -> Result<aria_voice::history::ClearHistoryResult, ClientError> {
        self.client.clear_history(section)
    }

    pub fn vocabulary_status(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        self.client.vocabulary_status(directory)
    }

    pub fn vocabulary_refresh(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        self.client.vocabulary_refresh(directory)
    }

    pub fn add_word(
        &self,
        word: &str,
    ) -> Result<aria_indexer::dictionary::AddWordOutcome, ClientError> {
        self.client.add_word(word)
    }

    pub fn remove_word(
        &self,
        word: &str,
    ) -> Result<aria_indexer::dictionary::RemoveWordOutcome, ClientError> {
        self.client.remove_word(word)
    }

    pub fn list_words(&self) -> Result<Vec<String>, ClientError> {
        self.client.list_words()
    }

    pub fn vocabulary_forget(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        self.client.vocabulary_forget(directory)
    }

    pub fn get_settings(&self) -> Result<SettingsSnapshot, ClientError> {
        self.client.get_settings()
    }

    /// Whether settings.toml is valid, and what waits for a restart.
    pub fn settings_status(&self) -> Result<aria_settings::SettingsStatus, ClientError> {
        self.client.settings_status()
    }

    /// Subscribes to the daemon's events on this session's connection.
    pub fn events(&self) -> Result<EventStream, ClientError> {
        self.client.subscribe()
    }

    pub fn update_settings(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
    ) -> Result<UpdateResult, ClientError> {
        self.client.update_settings(expected_revision, patch)
    }

    /// Connects to a running daemon and never starts one: a ticketed chat
    /// outlives its request, which a temporary daemon would not.
    pub fn connect_at(paths: &PreparedRuntimePaths) -> Result<Self, StartupError> {
        connect_existing(paths).map(Self::existing)
    }

    fn existing(client: DaemonClient) -> Self {
        Self {
            client,
            _daemon: None,
        }
    }

    fn temporary(client: DaemonClient, daemon: SpawnedRuntime) -> Self {
        Self {
            client,
            _daemon: Some(daemon),
        }
    }
}

impl DaemonSession {
    /// `output` names the exact transcript file. The daemon resolves
    /// nothing, so a relative path is made absolute here.
    pub fn system_transcription_start(
        &self,
        output: Option<PathBuf>,
    ) -> Result<SystemTranscriptionStarted, SystemTranscriptionCommandError> {
        let output = output
            .map(|path| {
                std::path::absolute(&path)
                    .map_err(|_error| SystemTranscriptionCommandError::UnresolvableOutput(path))
            })
            .transpose()?;
        self.client
            .system_transcription_start(output.map(|path| path.display().to_string()))
            .map_err(SystemTranscriptionCommandError::Call)
    }

    /// Records the samples and stores the voice they agree on. Progress
    /// arrives on the event stream, so a caller that wants to prompt the
    /// person subscribes before calling.
    pub fn enroll(&self, request: EnrollmentRequest) -> Result<EnrollmentResult, ClientError> {
        self.client.enroll(request)
    }

    pub fn list_speakers(&self) -> Result<Vec<EnrolledSpeaker>, ClientError> {
        self.client.list_speakers()
    }

    pub fn remove_speaker(&self, name: &SpeakerName) -> Result<(), ClientError> {
        self.client.remove_speaker(name.to_string())
    }

    pub fn set_owner(&self, name: &SpeakerName) -> Result<(), ClientError> {
        self.client.set_owner(name.to_string())
    }

    pub fn system_transcription_stop(&self) -> Result<SystemTranscriptionStopped, ClientError> {
        self.client.system_transcription_stop()
    }

    pub fn system_transcription_status(&self) -> Result<SystemTranscriptionSnapshot, ClientError> {
        self.client.system_transcription_status()
    }

    /// Follows the running system transcription. Subscribed before the status
    /// check, so a system transcription ending in between is not missed.
    pub fn follow_system_transcription(
        &self,
    ) -> Result<SystemTranscriptionFollow, SystemTranscriptionCommandError> {
        let events = self
            .client
            .subscribe()
            .map_err(SystemTranscriptionCommandError::Call)?;
        let status = self
            .system_transcription_status()
            .map_err(SystemTranscriptionCommandError::Call)?;
        if !status.running {
            return Err(SystemTranscriptionCommandError::NotRunning);
        }
        Ok(SystemTranscriptionFollow {
            events,
            transcript: status.transcript,
            speaker_model: status.speaker_model,
            ended: false,
        })
    }
}

/// The stages of a running system transcription, ending with `Stopped` or
/// `Failed`. Ends early when the daemon closes the stream.
pub struct SystemTranscriptionFollow {
    events: EventStream,
    pub transcript: PathBuf,
    /// From the status read, since Started may go out before this subscribes.
    pub speaker_model: SpeakerModel,
    ended: bool,
}

impl Iterator for SystemTranscriptionFollow {
    type Item = Result<SystemTranscriptionStage, ClientError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.ended {
            return None;
        }
        loop {
            match self.events.next()? {
                Ok(DaemonEvent::SystemTranscription(stage)) => {
                    self.ended = matches!(
                        stage,
                        SystemTranscriptionStage::Stopped { .. }
                            | SystemTranscriptionStage::Failed { .. }
                    );
                    return Some(Ok(stage));
                }
                Ok(_) => {}
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

/// An ask the daemon has taken, with the stream its reply arrives on.
pub struct TakenAsk {
    ticket: Ticket,
    chat: Option<ChatKey>,
    events: EventStream,
}

impl TakenAsk {
    pub fn ticket(&self) -> Ticket {
        self.ticket
    }

    /// The named chat the ask continues, as the daemon named it.
    /// `None` for a folder's own chat and for a prompt run.
    pub fn chat(&self) -> Option<&ChatKey> {
        self.chat.as_ref()
    }

    /// Waits for the reply, skipping every other event on the way. Each
    /// stage of this chat passes through `observe` first, so a caller can
    /// show progress.
    pub fn reply(self, observe: impl FnMut(&ChatStage)) -> Result<ChatReply, ReplyError> {
        reply_from(self.ticket, self.events, observe)
    }
}

fn reply_from(
    ticket: Ticket,
    events: impl IntoIterator<Item = Result<DaemonEvent, ClientError>>,
    mut observe: impl FnMut(&ChatStage),
) -> Result<ChatReply, ReplyError> {
    for event in events {
        let DaemonEvent::Chat(stage) = event? else {
            continue;
        };
        if stage.ticket != ticket {
            continue;
        }
        observe(&stage);
        match stage.kind {
            ChatStageKind::Working(..) => {}
            ChatStageKind::Replied(reply) => return Ok(reply),
            ChatStageKind::Failed { code, message } => {
                return Err(ReplyError::Failed(RpcFailure::new(code, message)));
            }
        }
    }
    Err(ReplyError::DaemonStopped(ticket))
}

/// How to settle a question that names two projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clarify {
    /// Ask aloud and record one answer, ending it the same way as the question.
    Aloud { stop_mode: StopMode },
    /// Refuse: nobody is listening for a question.
    Refuse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Routing {
    Ready {
        request: ChatRequest,
        /// Set when the text named a project: the one to keep for later chats.
        focus: Option<Focus>,
    },
    /// The question or the answer was stopped before it ended.
    Stopped,
}

#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error("failed to read the chat settings")]
    Config(#[from] ConfigError),

    #[error(transparent)]
    Projects(#[from] ProjectsError),

    #[error(transparent)]
    Request(#[from] ChatRequestError),

    #[error("the question names {}", .0.names().join(" and "))]
    Ambiguous(Ambiguous),

    #[error("heard {heard:?}, not {}", candidates.names().join(" or "))]
    Unresolved {
        heard: String,
        candidates: Ambiguous,
    },

    #[error("the question cannot be spoken")]
    Question(#[from] SpeechTextError),

    #[error("some speech may be missing. Aria sent nothing to the assistant. Please ask again.")]
    IncompleteRecording(crate::RecordingIssue),

    #[error(transparent)]
    Call(#[from] ClientError),
}

#[derive(Debug, thiserror::Error)]
pub enum ReplyError {
    /// The daemon's verdict, whether the chat failed or the stream carrying it did.
    #[error(transparent)]
    Failed(RpcFailure),

    #[error("the daemon stopped before answering ticket {0}")]
    DaemonStopped(Ticket),

    #[error(transparent)]
    Stream(ClientError),
}

impl From<ClientError> for ReplyError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Rpc(failure) => Self::Failed(failure),
            error => Self::Stream(error),
        }
    }
}

pub use aria_voice::system_transcription::{
    SystemTranscriptionSnapshot, SystemTranscriptionStarted, SystemTranscriptionStopped,
};

#[derive(Debug, thiserror::Error)]
pub enum SystemTranscriptionCommandError {
    #[error("cannot resolve the output path {}", .0.display())]
    UnresolvableOutput(PathBuf),

    #[error("nothing is transcribing")]
    NotRunning,

    #[error(transparent)]
    Call(ClientError),
}

fn classify_wake_word_status(status: ServingStatus) -> WakeWordStatus {
    match status {
        ServingStatus::Serving => WakeWordStatus::Listening,
        ServingStatus::NotServing => WakeWordStatus::Degraded,
        ServingStatus::Unknown | ServingStatus::ServiceUnknown => WakeWordStatus::Disabled,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeWordStatus {
    Listening,
    Degraded,
    Disabled,
    Stopped,
}

#[derive(Debug, thiserror::Error)]
pub enum WakeWordStatusError {
    #[error("failed to prepare the daemon runtime paths")]
    Runtime(#[source] RuntimeError),

    #[error(transparent)]
    Connect(#[from] ConnectError),

    #[error("failed to query wake-word status")]
    Query(#[source] ClientError),
}

#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    #[error(transparent)]
    Connect(#[from] ConnectError),

    #[error("failed to prepare the daemon runtime paths")]
    Runtime(#[source] RuntimeError),

    #[error(
        "no Aria daemon is running, and on {} dictated text survives only while the process that copied it does; start `aria daemon` first",
        std::env::consts::OS
    )]
    DaemonRequired,

    #[error("no Aria daemon is running; start `aria daemon` first")]
    NotRunning,

    #[error("failed to construct the temporary Aria daemon")]
    Build(#[source] DaemonError),

    #[error("the temporary Aria daemon did not survive startup")]
    Daemon(#[source] DaemonFailure),

    #[error("Aria daemon at {} accepted a connection but did not report readiness", socket.display())]
    Readiness {
        socket: PathBuf,
        #[source]
        source: ClientError,
    },

    #[error("Aria daemon did not become responsive at {}", socket.display())]
    StartupTimeout {
        socket: PathBuf,
        #[source]
        last_error: ConnectError,
    },
}

fn start_temporary(
    daemon: SpawnedRuntime,
    paths: &PreparedRuntimePaths,
    deadline: Instant,
) -> Result<DaemonSession, StartupError> {
    match await_spawned(paths, deadline) {
        Ok(client) => Ok(DaemonSession::temporary(client, daemon)),
        Err(error) => match daemon.stop() {
            Ok(()) => Err(error),
            Err(failure) => Err(StartupError::Daemon(failure)),
        },
    }
}

/// Waits for the daemon this call just spawned. It owns the socket already, so
/// both a refused connection and an unready answer mean startup in progress —
/// unlike `connect_to_required`, where an absent daemon never arrives.
fn await_spawned(
    paths: &PreparedRuntimePaths,
    deadline: Instant,
) -> Result<DaemonClient, StartupError> {
    loop {
        let pending = match probe_daemon(paths.socket_path()) {
            Ok(Liveness::Ready(client)) => return Ok(client),
            Ok(Liveness::NotRunning(error)) => ProbeError::Connect(error),
            Ok(Liveness::Starting(error)) => ProbeError::Readiness(error),
            Err(error) => return Err(probe_error(paths, error)),
        };

        if Instant::now() >= deadline {
            return Err(gave_up(paths, pending));
        }
        thread::sleep(CONNECT_RETRY_INTERVAL);
    }
}

/// Connects where a press may not start the daemon it needs, so an absent
/// daemon is an instruction to the user rather than something to wait for.
fn connect_to_required(paths: &PreparedRuntimePaths) -> Result<DaemonClient, StartupError> {
    connect_existing(paths).map_err(|error| match error {
        StartupError::NotRunning => StartupError::DaemonRequired,
        other => other,
    })
}

fn connect_existing(paths: &PreparedRuntimePaths) -> Result<DaemonClient, StartupError> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;

    loop {
        let pending = match probe_daemon(paths.socket_path()) {
            Ok(Liveness::Ready(client)) => return Ok(client),
            Ok(Liveness::NotRunning(_)) => return Err(StartupError::NotRunning),
            Ok(Liveness::Starting(error)) => ProbeError::Readiness(error),
            Err(error) => return Err(probe_error(paths, error)),
        };

        if Instant::now() >= deadline {
            return Err(gave_up(paths, pending));
        }
        thread::sleep(CONNECT_RETRY_INTERVAL);
    }
}

fn gave_up(paths: &PreparedRuntimePaths, error: ProbeError) -> StartupError {
    match error {
        ProbeError::Connect(last_error) => StartupError::StartupTimeout {
            socket: paths.socket_path().to_path_buf(),
            last_error,
        },
        ProbeError::Readiness(_) => probe_error(paths, error),
    }
}

fn probe_error(paths: &PreparedRuntimePaths, error: ProbeError) -> StartupError {
    match error {
        ProbeError::Connect(error) => error.into(),
        ProbeError::Readiness(source) => StartupError::Readiness {
            socket: paths.socket_path().to_path_buf(),
            source,
        },
    }
}

/// What the running daemon waits on a restart for; nothing when no daemon
/// runs.
pub fn restart_required_keys() -> Result<Vec<String>, ClientError> {
    let Ok(paths) = PreparedRuntimePaths::for_current_user() else {
        return Ok(Vec::new());
    };
    let Ok(session) = DaemonSession::connect_at(&paths) else {
        return Ok(Vec::new());
    };
    Ok(session.settings_status()?.restart_required)
}

#[cfg(test)]
mod tests {
    use crate::RecordingIssue::{Gap, Truncated};
    use crate::daemon::Daemon;
    use crate::daemon::testing::HostedDaemon;
    use aria_assistant::chat::Step;
    use aria_kit::audio::RecordingReader;
    use aria_kit::cancel::CancelToken;
    use aria_platform::runtime::RuntimePaths;
    use aria_settings::config::AssistantId;
    use aria_voice::dictation::{
        Cleanup, DictationError, DictationEventEmitter, DictationExecutor, DictationSettings,
        Executed, ExecutionControl, PressAudio, Transcribed,
    };
    use aria_voice::speech::SpeechStage;
    use aria_voice::stt::Language;
    use std::sync::Arc;

    use super::*;

    struct SpokenAnswer(DictationResult);

    impl DictationExecutor for SpokenAnswer {
        fn execute(
            &self,
            _: DictationSettings,
            _: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            Ok(Executed {
                result: self.0.clone(),
                return_offer: None,
                delivered: None,
            })
        }

        fn transcribe(
            &self,
            _: &mut RecordingReader,
            _: &Language,
            _: bool,
            _: Option<&aria_settings::Directory>,
            _: &Cleanup,
            _: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            panic!("a spoken answer never retries history")
        }
    }

    #[test]
    fn incomplete_speech_is_readable_but_never_asks_or_selects_a_project() {
        let home = tempfile::tempdir().unwrap();
        for name in ["orchard", "forest"] {
            std::fs::create_dir_all(home.path().join(name).join(".git")).unwrap();
        }
        let mut config = crate::daemon::config::load_chat(&aria_settings::testing::file(""));
        config.project_roots.push(home.path().to_owned());
        let projects = Projects::load_with(home.path(), &config).unwrap();
        let Mention::Several(candidates) = projects.mentioned("compare orchard and forest") else {
            panic!("the question names both projects");
        };
        for recording_issue in [Some(Gap), Some(Truncated), None] {
            let heard = DictationResult {
                text: "orchard".to_owned(),
                recording_issue,
                own_voice: true,
            };
            let daemon = HostedDaemon::scripted(SpokenAnswer(heard.clone()));
            let session = daemon.session();
            let mode = StopMode::OnSilence;
            let raw = session.transcribe(mode, |_| {}).unwrap();
            assert_eq!(raw.as_ref(), Some(&heard));
            let question = session.transcribe_for_ask(mode, ProjectChoice::Off, |_| {});
            let choice = session.record_project_choice(candidates.clone(), mode);
            if let Some(issue) = recording_issue {
                assert!(matches!(question, Err(RouteError::IncompleteRecording(i)) if i == issue));
                assert!(matches!(choice, Err(RouteError::IncompleteRecording(i)) if i == issue));
            } else {
                assert_eq!(question.unwrap(), Some(heard));
                assert_eq!(
                    choice.unwrap().unwrap(),
                    candidates.pick("orchard").unwrap()
                );
            }
            drop(session);
            daemon.stop();
        }
    }

    #[test]
    fn a_missing_history_entry_reads_as_missing_and_deletes_as_done() {
        use aria_settings::rpc::RpcErrorCode;

        let daemon = HostedDaemon::configured(|_| String::new());
        let session = daemon.session();
        let code = |error: ClientError| match error {
            ClientError::Rpc(failure) => failure.code,
            other => panic!("{other}"),
        };

        assert_eq!(
            code(session.get_history(7).err().expect("no entry 7")),
            RpcErrorCode::HistoryMissing
        );
        assert_eq!(
            code(session.history_thread(7).expect_err("no entry 7")),
            RpcErrorCode::HistoryMissing
        );
        session.delete_history(7).expect("a missing entry deletes");
        drop(session);
        daemon.stop();
    }

    #[test]
    fn a_daemon_without_a_wake_word_reports_it_disabled() {
        let directory = tempfile::TempDir::new().expect("the test directory should be created");
        // On demand, so it serves without a model and never monitors a wake word.
        let daemon = Daemon::builder()
            .runtime_dir(directory.path())
            .lifetime(DaemonLifetime::OnDemand)
            .open()
            .expect("the daemon should configure")
            .spawn()
            .expect("the daemon should spawn");
        let paths = RuntimePaths::in_directory(directory.path().to_path_buf())
            .prepare()
            .expect("the runtime directory should be usable");

        let status = DaemonSession::wake_word_status_at(&paths);

        assert!(
            matches!(status, Ok(WakeWordStatus::Disabled)),
            "a daemon with no wake word should say so, got {status:?}"
        );
        let readiness = DaemonClient::connect(paths.socket_path())
            .expect("the daemon accepts")
            .check_service_ready(WAKE_WORD_HEALTH_SERVICE);
        assert!(
            matches!(readiness, Err(ClientError::NotProvided)),
            "waiting will not bring the wake word up, got {readiness:?}"
        );
        daemon.stopper().stop();
        daemon
            .join()
            .expect("the stopped daemon should exit cleanly");
    }

    fn chat(ticket: u64, kind: ChatStageKind) -> Result<DaemonEvent, ClientError> {
        Ok(DaemonEvent::Chat(ChatStage {
            ticket: Ticket(ticket),
            assistant_id: AssistantId::Codex,
            kind,
        }))
    }

    #[test]
    fn a_pending_chat_shows_its_own_stages_and_returns_its_reply() {
        let mine = ChatReply {
            text: "one".to_owned(),
            delivery_error: None,
            copied: false,
            history_entry_id: None,
        };
        let events = vec![
            chat(2, ChatStageKind::Working(Step::Thinking)),
            chat(1, ChatStageKind::Working(Step::Thinking)),
            chat(1, ChatStageKind::Working(Step::Reading)),
            Ok(DaemonEvent::Speech(SpeechStage::Spoken)),
            chat(1, ChatStageKind::Replied(mine.clone())),
            chat(2, ChatStageKind::Replied(mine.clone())),
        ];
        let mut seen = Vec::new();

        let reply = reply_from(Ticket(1), events, |stage| seen.push(stage.kind.clone()));

        assert_eq!(reply.expect("the reply arrives"), mine);
        assert_eq!(
            seen,
            [
                ChatStageKind::Working(Step::Thinking),
                ChatStageKind::Working(Step::Reading),
                ChatStageKind::Replied(mine)
            ]
        );
    }

    #[test]
    fn a_verdict_on_the_stream_fails_the_chat_like_one_on_the_ask() {
        let refused = RpcFailure::new(aria_settings::rpc::RpcErrorCode::Cancelled, "cancelled");
        let reply = reply_from(Ticket(1), [Err(ClientError::Rpc(refused.clone()))], |_| {});

        assert!(matches!(reply, Err(ReplyError::Failed(failure)) if failure == refused));
    }

    #[test]
    fn a_stream_that_ends_first_is_the_daemon_stopping() {
        let reply = reply_from(
            Ticket(1),
            [chat(1, ChatStageKind::Working(Step::Thinking))],
            |_| {},
        );

        assert!(matches!(reply, Err(ReplyError::DaemonStopped(Ticket(1)))));
    }

    #[test]
    fn wake_health_has_one_domain_status_per_wire_status() {
        assert_eq!(
            classify_wake_word_status(ServingStatus::Serving),
            WakeWordStatus::Listening
        );
        assert_eq!(
            classify_wake_word_status(ServingStatus::NotServing),
            WakeWordStatus::Degraded
        );
        assert_eq!(
            classify_wake_word_status(ServingStatus::Unknown),
            WakeWordStatus::Disabled
        );
        assert_eq!(
            classify_wake_word_status(ServingStatus::ServiceUnknown),
            WakeWordStatus::Disabled
        );
    }
}
