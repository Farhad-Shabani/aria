//! Typed gRPC client for the Aria daemon.
//!
//! Synchronous: each client owns a single-threaded tokio runtime and blocks on it.

use super::{protocol, wire};
use aria_assistant::chat::{
    AskCall, AssistantModel, ChatStage, ChatTarget, CheckedAssistant, PromptCall, SignInMethod,
    SignInProgress, Ticket,
};
use aria_platform::hotkey::HotkeyState;

use crate::daemon::ExecutableState;
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{
    ChatKey, ChatName, SettingsPatch, SettingsSnapshot, SettingsStatus, UpdateResult,
};
use aria_voice::dictation::{DictationOutcome, DictationRequest, DictationStage, RecordingId};
use aria_voice::enrollment::{
    EnrolledSpeaker, EnrollmentRequest, EnrollmentResult, EnrollmentStage,
};
use aria_voice::speech::{SpeechOutcome, SpeechRequest, SpeechStage};
use aria_voice::system_transcription::{
    Answer, SessionStage, SystemTranscriptionSnapshot, SystemTranscriptionStarted,
    SystemTranscriptionStopped,
};
use protocol::TransportFailure;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::{Channel, Endpoint};
use tonic_health::pb::HealthCheckRequest;
use tonic_health::pb::health_check_response::ServingStatus;
use tonic_health::pb::health_client::HealthClient;

/// Bounded by the longest dictation: recording, transcribing, delivery.
const DICTATION_TIMEOUT: Duration = Duration::from_secs(670);
/// Base client deadline for one utterance; grows with the text.
const SPEECH_BASE_TIMEOUT: Duration = Duration::from_secs(45);
const SPEECH_TIMEOUT_BYTES_PER_SECOND: u64 = 10;
/// For everything that answers immediately: settings, subscriptions.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Listing an assistant's models, or checking it: the local provider's
/// check lists its models.
const ASSISTANT_QUERY_TIMEOUT: Duration = Duration::from_secs(40);
/// Longer than the daemon's own sign-in limit, so it fires only if the
/// daemon never ends the sign-in.
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(11 * 60);
/// A refresh walks the project folder and compiles its names.
const VOCABULARY_REFRESH_TIMEOUT: Duration = Duration::from_secs(120);
/// Stop waits for the system transcription's final decode to drain.
const SYSTEM_TRANSCRIPTION_STOP_TIMEOUT: Duration = Duration::from_secs(30);
/// One enrollment sample waits out the daemon's no-speech timeout and then
/// however long the person speaks. Ten samples is the ceiling the daemon
/// accepts, and the margin is for the model load before the first one.
const ENROLL_TIMEOUT: Duration = Duration::from_secs(10 * 45 + 60);
const READINESS_TIMEOUT: Duration = Duration::from_secs(1);

/// A tokio runtime that is safe to drop anywhere: plain `Runtime` drop
/// blocks — and panics inside another runtime's async context.
struct ClientRuntime {
    runtime: Option<tokio::runtime::Runtime>,
}

impl ClientRuntime {
    fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    fn block_on<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        self.runtime
            .as_ref()
            .expect("the runtime exists until drop")
            .block_on(future)
    }

    fn enter(&self) -> tokio::runtime::EnterGuard<'_> {
        self.runtime
            .as_ref()
            .expect("the runtime exists until drop")
            .enter()
    }
}

impl Drop for ClientRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("failed to establish daemon connection at {}", path.display())]
pub struct ConnectError {
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

impl ConnectError {
    pub(crate) fn is_daemon_unavailable(&self) -> bool {
        matches!(
            self.source.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("failed to build the daemon client runtime")]
    Runtime(#[source] std::io::Error),

    /// The daemon refused the request and said why.
    #[error(transparent)]
    Rpc(RpcFailure),

    /// The request did not reach a handler that could answer it.
    #[error("daemon request failed ({kind:?}): {message}")]
    Transport {
        kind: TransportFailure,
        message: String,
    },

    #[error("the daemon is not ready to serve")]
    NotServing,

    #[error("the running daemon does not provide this service")]
    NotProvided,

    #[error("daemon request timed out after {}s", .0.as_secs())]
    Timeout(Duration),

    #[error("daemon returned a malformed response: {0}")]
    MalformedResponse(String),
}

impl ClientError {
    pub(crate) fn is_transient_readiness_failure(&self) -> bool {
        match self {
            // Cancelled covers a daemon torn down mid-request.
            Self::NotServing
            | Self::Timeout(_)
            | Self::Transport {
                kind:
                    TransportFailure::Unavailable
                    | TransportFailure::DeadlineExceeded
                    | TransportFailure::Cancelled,
                ..
            } => true,
            Self::Transport {
                kind: TransportFailure::Unimplemented | TransportFailure::Other,
                ..
            }
            | Self::Runtime(_)
            | Self::Rpc(_)
            | Self::NotProvided
            | Self::MalformedResponse(_) => false,
        }
    }
}

pub struct DaemonClient {
    runtime: Arc<ClientRuntime>,
    channel: Channel,
}

impl DaemonClient {
    /// One unary call: the deadline is announced to the daemon and enforced
    /// here, and a failed status becomes the client's error.
    fn call<T, R, F>(
        &self,
        deadline: Duration,
        message: T,
        send: impl FnOnce(tonic::Request<T>) -> F,
    ) -> Result<R, ClientError>
    where
        F: std::future::Future<Output = Result<tonic::Response<R>, tonic::Status>>,
    {
        let mut request = tonic::Request::new(message);
        request.set_timeout(deadline);
        self.runtime
            .block_on(with_deadline(deadline, send(request)))?
            .map(tonic::Response::into_inner)
            .map_err(status_error)
    }

    /// Probes the socket synchronously, so an absent daemon surfaces here;
    /// the gRPC channel itself connects on first use.
    pub(crate) fn connect(socket_path: impl AsRef<Path>) -> Result<Self, ConnectError> {
        let socket_path = socket_path.as_ref();
        let probe = std::os::unix::net::UnixStream::connect(socket_path).map_err(|source| {
            ConnectError {
                path: socket_path.to_path_buf(),
                source,
            }
        })?;
        drop(probe);

        let runtime = ClientRuntime::new().map_err(|source| ConnectError {
            path: socket_path.to_path_buf(),
            source,
        })?;
        let endpoint = Endpoint::from_shared(format!("unix://{}", socket_path.display())).map_err(
            |error| ConnectError {
                path: socket_path.to_path_buf(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, error),
            },
        )?;
        // The channel's background worker spawns onto the ambient runtime.
        let channel = {
            let _runtime_context = runtime.enter();
            endpoint.connect_lazy()
        };

        Ok(Self {
            runtime: Arc::new(runtime),
            channel,
        })
    }

    /// Checks once whether the daemon is healthy. The caller retries on
    /// [`ClientError::is_transient_readiness_failure`].
    pub(crate) fn check_ready(&mut self) -> Result<(), ClientError> {
        self.check_service_ready("")
    }
}

/// Where a daemon is in its life, judged once from its socket.
pub enum Liveness {
    /// Nothing accepts on the socket.
    NotRunning(ConnectError),
    /// The socket accepts but the daemon has not reported readiness yet.
    Starting(ClientError),
    Ready(DaemonClient),
}

#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error(transparent)]
    Connect(ConnectError),

    #[error(transparent)]
    Readiness(ClientError),
}

/// One liveness check. Callers that wait loop over it with their own deadline.
pub fn probe_daemon(socket_path: &Path) -> Result<Liveness, ProbeError> {
    let mut client = match DaemonClient::connect(socket_path) {
        Ok(client) => client,
        Err(error) if error.is_daemon_unavailable() => return Ok(Liveness::NotRunning(error)),
        Err(error) => return Err(ProbeError::Connect(error)),
    };
    match client.check_ready() {
        Ok(()) => Ok(Liveness::Ready(client)),
        Err(error) if error.is_transient_readiness_failure() => Ok(Liveness::Starting(error)),
        Err(error) => Err(ProbeError::Readiness(error)),
    }
}

/// Where a persistent daemon's speech model stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechModelStatus {
    /// Not loaded yet. A press records and waits for it.
    Loading,
    Ready,
    /// Its last load failed, or its engine couldn't be set up. The next
    /// press is refused or builds the engine, and the model loads again.
    Failed,
}

impl DaemonClient {
    /// None when the daemon reports no speech model, as an on-demand one
    /// doesn't.
    pub fn speech_model_status(&mut self) -> Result<Option<SpeechModelStatus>, ClientError> {
        Ok(speech_model_status(
            self.service_status(super::DICTATION_HEALTH_SERVICE)?,
        ))
    }

    pub fn check_service_ready(&mut self, service: &str) -> Result<(), ClientError> {
        match self.service_status(service)? {
            ServingStatus::Serving => Ok(()),
            ServingStatus::Unknown | ServingStatus::NotServing => Err(ClientError::NotServing),
            // The daemon never registered the service, so waiting will not help.
            ServingStatus::ServiceUnknown => Err(ClientError::NotProvided),
        }
    }

    /// None when the daemon can't read its executable, or reports a state
    /// newer than this build.
    pub fn executable_state(&self) -> Result<Option<ExecutableState>, ClientError> {
        let mut daemon =
            wire::daemon_service_client::DaemonServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::GetDaemonStatusRequest {},
            |request| daemon.get_status(request),
        )?;
        Ok(protocol::executable_state(&response))
    }

    /// None when the daemon has no state to report, or one newer than this
    /// build.
    pub fn hotkey_state(&self) -> Result<Option<HotkeyState>, ClientError> {
        let mut hotkey =
            wire::hotkey_service_client::HotkeyServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::GetHotkeyStatusRequest {},
            |request| hotkey.get_status(request),
        )?;
        Ok(protocol::hotkey_state(&response))
    }

    pub(crate) fn service_status(&mut self, service: &str) -> Result<ServingStatus, ClientError> {
        let mut health = HealthClient::new(self.channel.clone());
        let request = HealthCheckRequest {
            service: service.to_owned(),
        };
        let response = self
            .runtime
            .block_on(with_deadline(READINESS_TIMEOUT, health.check(request)))?;

        match response {
            Ok(response) => Ok(response.into_inner().status()),
            // The health service answers NOT_FOUND for a name nobody registered.
            Err(status) if status.code() == tonic::Code::NotFound => {
                Ok(ServingStatus::ServiceUnknown)
            }
            Err(status) => Err(status_error(status)),
        }
    }

    /// Runs one press to its end. Each stage passes through `observe`
    /// first, so a caller can act on the recording's start and end.
    ///
    /// The daemon ends a press sooner itself. The deadline is the backstop
    /// for one that stopped answering.
    pub(crate) fn request_dictation(
        &self,
        request: DictationRequest,
        observe: impl FnMut(&DictationStage),
    ) -> Result<DictationOutcome, ClientError> {
        let mut dictation =
            wire::dictation_service_client::DictationServiceClient::new(self.channel.clone());
        let messages = self.open_stream(
            DICTATION_TIMEOUT,
            dictation.start(wire::StartDictationRequest::from(request)),
        )?;
        outcome_from(messages, observe)
    }

    /// Opens a server stream under one deadline that spans the whole call,
    /// from opening it to its last message. tonic's own timeout would not
    /// do: it covers the call only until the stream is handed back.
    fn open_stream<T>(
        &self,
        timeout: Duration,
        open: impl std::future::Future<
            Output = Result<tonic::Response<tonic::Streaming<T>>, tonic::Status>,
        >,
    ) -> Result<DeadlineStream<'_, T>, ClientError> {
        // Built inside the runtime: the timer needs its driver.
        let (deadline, opened) = self.runtime.block_on(async {
            let deadline = tokio::time::Instant::now() + timeout;
            (deadline, tokio::time::timeout_at(deadline, open).await)
        });
        let stream = opened
            .map_err(|_elapsed| ClientError::Timeout(timeout))?
            .map_err(status_error)?
            .into_inner();
        Ok(DeadlineStream {
            stream,
            deadline,
            timeout,
            runtime: &self.runtime,
        })
    }

    pub(crate) fn request_speech(
        &self,
        request: SpeechRequest,
    ) -> Result<SpeechOutcome, ClientError> {
        let deadline = SPEECH_BASE_TIMEOUT
            + Duration::from_secs(
                request.text.as_str().len() as u64 / SPEECH_TIMEOUT_BYTES_PER_SECOND,
            );
        let mut speech =
            wire::speech_service_client::SpeechServiceClient::new(self.channel.clone());
        let response = self.call(deadline, wire::SpeakRequest::from(request), |request| {
            speech.speak(request)
        })?;

        SpeechOutcome::try_from(response).map_err(ClientError::from)
    }

    /// Ends the named recording; answers whether it was the one running.
    /// The `request_dictation` it belongs to then ends with the text.
    pub(crate) fn stop_dictation(&self, recording: RecordingId) -> Result<bool, ClientError> {
        let mut dictation =
            wire::dictation_service_client::DictationServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::StopDictationRequest {
                recording_id: recording.0,
            },
            |request| dictation.stop(request),
        )?;

        Ok(response.was_recording)
    }

    pub(crate) fn list_assistant_models(
        &self,
        assistant_id: AssistantId,
    ) -> Result<Vec<AssistantModel>, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            ASSISTANT_QUERY_TIMEOUT,
            wire::ListAssistantModelsRequest {
                assistant_id: wire::AssistantId::from(assistant_id) as i32,
            },
            |request| chat.list_models(request),
        )?;
        Ok(response.try_into()?)
    }

    /// Starts no sign-in.
    pub(crate) fn check_assistant(
        &self,
        assistant_id: AssistantId,
    ) -> Result<CheckedAssistant, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            ASSISTANT_QUERY_TIMEOUT,
            wire::CheckAssistantRequest {
                assistant_id: wire::AssistantId::from(assistant_id) as i32,
                wait_for_sign_in: false,
            },
            |request| chat.check_assistant(request),
        )?;
        let checked = CheckedAssistant::try_from(
            response
                .assistant
                .ok_or(protocol::ProtocolError::MissingBody("checked assistant"))?,
        )?;
        if checked.assistant_id != assistant_id {
            return Err(ClientError::MalformedResponse(
                "the daemon checked another assistant".to_owned(),
            ));
        }
        Ok(checked)
    }

    pub(crate) fn list_assistants(&self) -> Result<Vec<CheckedAssistant>, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            ASSISTANT_QUERY_TIMEOUT,
            wire::ListAssistantsRequest::all(),
            |request| chat.list_assistants(request),
        )?;
        Ok(response.try_into()?)
    }

    pub(crate) fn sign_in(
        &self,
        assistant_id: AssistantId,
        method: SignInMethod,
        progress: impl FnMut(SignInProgress),
    ) -> Result<CheckedAssistant, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let request = wire::SignInAssistantRequest {
            assistant_id: wire::AssistantId::from(assistant_id) as i32,
            method: wire::SignInMethod::from(method) as i32,
        };
        let mut messages = self.open_stream(SIGN_IN_TIMEOUT, chat.sign_in(request))?;
        let signed_in = signed_in_from(&mut messages, assistant_id, method, progress);
        if signed_in.is_err() {
            // Hanging up cancels the sign-in. The reset a dropped stream
            // queues leaves only while the runtime runs, so run it once.
            drop(messages);
            self.runtime.block_on(tokio::task::yield_now());
        }
        signed_in
    }

    /// Where a chat goes when the caller has no working directory.
    pub(crate) fn resolve_chat_target(&self) -> Result<ChatTarget, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::ResolveChatTargetRequest {},
            |request| chat.resolve(request),
        )?;

        ChatTarget::try_from(response).map_err(ClientError::from)
    }

    /// Answers as soon as the ask is taken. The reply follows on the event
    /// stream.
    pub(crate) fn ask(&self, call: AskCall) -> Result<(Ticket, Option<ChatKey>), ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(REQUEST_TIMEOUT, wire::AskRequest::from(call), |request| {
            chat.ask(request)
        })?;

        <(Ticket, Option<ChatKey>)>::try_from(response).map_err(ClientError::from)
    }

    /// Answers with the ticket as soon as the run is taken. The result follows on the event stream,
    /// as a chat's reply does.
    pub(crate) fn run_prompt(&self, call: PromptCall) -> Result<Ticket, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::RunPromptRequest::from(call),
            |request| chat.run_prompt(request),
        )?;

        Ok(Ticket::from(response))
    }

    /// Ends the chat; answers whether it was still pending.
    pub(crate) fn cancel_ask(&self, ticket: Ticket) -> Result<bool, ClientError> {
        let mut chat = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::CancelAskRequest::from(ticket),
            |request| chat.cancel(request),
        )?;

        Ok(response.was_pending)
    }

    /// Stops the current utterance, if any; answers whether one was running.
    pub(crate) fn stop_speech(&self) -> Result<bool, ClientError> {
        let mut speech =
            wire::speech_service_client::SpeechServiceClient::new(self.channel.clone());
        let response = self.call(REQUEST_TIMEOUT, wire::StopSpeechRequest {}, |request| {
            speech.stop(request)
        })?;

        Ok(response.stop_requested)
    }

    pub(crate) fn list_history(
        &self,
        query: aria_voice::history::HistoryQuery,
    ) -> Result<aria_voice::history::HistoryPage, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::ListHistoryRequest {
            section: query
                .section
                .map(|section| wire::HistorySection::from(section) as i32),
            query: query.query,
            before_id: query.before_id,
            collapse_chats: query.collapse_chats,
            limit: u32::try_from(query.limit).map_err(|_| {
                ClientError::Rpc(RpcFailure::new(
                    RpcErrorCode::InvalidRequest,
                    "invalid history limit",
                ))
            })?,
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| history.list(request))?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn clear_history(
        &self,
        section: Option<aria_voice::history::HistorySection>,
    ) -> Result<aria_voice::history::ClearHistoryResult, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::ClearHistoryRequest::from(section);
        let response = self.call(REQUEST_TIMEOUT, request, |request| history.clear(request))?;
        Ok(response.into())
    }

    pub(crate) fn stats(&self) -> Result<aria_voice::stats::StatsReport, ClientError> {
        let mut stats = wire::stats_service_client::StatsServiceClient::new(self.channel.clone());
        let response = self.call(REQUEST_TIMEOUT, wire::GetStatsRequest {}, |request| {
            stats.get(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn reset_stats(&self) -> Result<(), ClientError> {
        let mut stats = wire::stats_service_client::StatsServiceClient::new(self.channel.clone());
        self.call(REQUEST_TIMEOUT, wire::ResetStatsRequest {}, |request| {
            stats.reset(request)
        })?;
        Ok(())
    }

    pub(crate) fn rename_history(
        &self,
        id: u64,
        title: Option<&aria_voice::history::Title>,
    ) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::RenameHistoryRequest::from((id, title));
        let response = self.call(REQUEST_TIMEOUT, request, |request| history.rename(request))?;
        response.try_into().map_err(ClientError::from)
    }

    /// Reads a system transcription's transcript into the entry, up to Get's read limit.
    pub(crate) fn get_history(
        &self,
        id: u64,
    ) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::GetHistoryRequest { id };
        let response = self.call(REQUEST_TIMEOUT, request, |request| history.get(request))?;
        response.try_into().map_err(ClientError::from)
    }

    /// An entry already gone counts as deleted.
    pub(crate) fn delete_history(&self, id: u64) -> Result<(), ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::DeleteHistoryRequest { id };
        self.call(REQUEST_TIMEOUT, request, |request| history.delete(request))?;
        Ok(())
    }

    /// Newest first.
    pub(crate) fn history_thread(
        &self,
        entry_id: u64,
    ) -> Result<Vec<aria_voice::history::PromptResult>, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::GetThreadRequest { entry_id };
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            history.get_thread(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn get_chat(
        &self,
        query: aria_voice::history::ChatQuery,
    ) -> Result<aria_voice::history::ChatPage, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::GetChatRequest::from(query);
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            history.get_chat(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn rename_chat(
        &self,
        chat: ChatKey,
        name: &ChatName,
    ) -> Result<ChatKey, ClientError> {
        let mut service = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let request = wire::RenameChatRequest::from((chat, name));
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            service.rename_chat(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn delete_chat(&self, chat: ChatKey) -> Result<bool, ClientError> {
        let mut service = wire::chat_service_client::ChatServiceClient::new(self.channel.clone());
        let request = wire::DeleteChatRequest::from(chat);
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            service.delete_chat(request)
        })?;
        Ok(response.deleted)
    }

    pub(crate) fn retry_history(
        &self,
        id: u64,
        options: aria_voice::history::RetryOptions,
    ) -> Result<aria_voice::history::HistoryEntry, ClientError> {
        let mut history =
            wire::history_service_client::HistoryServiceClient::new(self.channel.clone());
        let request = wire::RegenerateHistoryRequest {
            id,
            engine_id: options.engine,
            language: options
                .language
                .map(|language| language.as_str().to_owned()),
        };
        let response = self.call(DICTATION_TIMEOUT, request, |request| {
            history.regenerate(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn vocabulary_status(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let request = wire::VocabularyRequest {
            directory: directory.map(|path| path.as_str().to_owned()),
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            vocabulary.get_status(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn vocabulary_refresh(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let request = wire::VocabularyRequest {
            directory: directory.map(|path| path.as_str().to_owned()),
        };
        let response = self.call(VOCABULARY_REFRESH_TIMEOUT, request, |request| {
            vocabulary.refresh(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn add_word(
        &self,
        word: &str,
    ) -> Result<aria_indexer::dictionary::AddWordOutcome, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let request = wire::AddWordRequest {
            word: word.to_owned(),
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            vocabulary.add_word(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn remove_word(
        &self,
        word: &str,
    ) -> Result<aria_indexer::dictionary::RemoveWordOutcome, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let request = wire::RemoveWordRequest {
            word: word.to_owned(),
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            vocabulary.remove_word(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn list_words(&self) -> Result<Vec<String>, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let response = self.call(REQUEST_TIMEOUT, wire::ListWordsRequest {}, |request| {
            vocabulary.list_words(request)
        })?;
        Ok(response.words)
    }

    pub(crate) fn vocabulary_forget(
        &self,
        directory: Option<&aria_settings::Directory>,
    ) -> Result<aria_indexer::Status, ClientError> {
        let mut vocabulary =
            wire::vocabulary_service_client::VocabularyServiceClient::new(self.channel.clone());
        let request = wire::VocabularyRequest {
            directory: directory.map(|path| path.as_str().to_owned()),
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| {
            vocabulary.forget(request)
        })?;
        response.try_into().map_err(ClientError::from)
    }

    pub(crate) fn get_settings(&self) -> Result<SettingsSnapshot, ClientError> {
        let mut settings =
            wire::settings_service_client::SettingsServiceClient::new(self.channel.clone());
        let request = wire::GetSettingsRequest {
            supported_assistant_ids: super::protocol::assistant_ids(),
        };
        let response = self.call(REQUEST_TIMEOUT, request, |request| settings.get(request))?;

        SettingsSnapshot::try_from(response).map_err(ClientError::from)
    }

    pub fn settings_status(&self) -> Result<SettingsStatus, ClientError> {
        let mut settings =
            wire::settings_service_client::SettingsServiceClient::new(self.channel.clone());
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::GetSettingsStatusRequest {},
            |request| settings.get_status(request),
        )?;
        Ok(SettingsStatus::try_from(response)?)
    }

    pub(crate) fn update_settings(
        &self,
        expected_revision: u64,
        patch: SettingsPatch,
    ) -> Result<UpdateResult, ClientError> {
        let mut settings =
            wire::settings_service_client::SettingsServiceClient::new(self.channel.clone());
        let request = wire::UpdateSettingsRequest::from((expected_revision, patch));
        let response = self.call(REQUEST_TIMEOUT, request, |request| settings.update(request))?;

        UpdateResult::try_from(response).map_err(ClientError::from)
    }

    pub(crate) fn system_transcription_start(
        &self,
        transcript_path: Option<String>,
        explained_version: Option<u32>,
        person_started: bool,
        follows_calls: bool,
    ) -> Result<SystemTranscriptionStarted, ClientError> {
        let mut system_transcription =
            wire::system_transcription_service_client::SystemTranscriptionServiceClient::new(
                self.channel.clone(),
            );
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::StartSystemTranscriptionRequest {
                transcript_path,
                explained_version,
                follows_calls,
                call_alert: None,
                shows_recording: false,
                person_started,
            },
            |request| system_transcription.start(request),
        )?;
        SystemTranscriptionStarted::try_from(response).map_err(ClientError::from)
    }

    pub(crate) fn enroll(
        &self,
        request: EnrollmentRequest,
    ) -> Result<EnrollmentResult, ClientError> {
        let name = request.name.clone();
        let mut speaker =
            wire::speaker_service_client::SpeakerServiceClient::new(self.channel.clone());
        let response = self.call(ENROLL_TIMEOUT, request.into(), |request| {
            speaker.enroll(request)
        })?;
        Ok(protocol::enrollment_result(name, response)?)
    }

    pub(crate) fn list_speakers(&self) -> Result<Vec<EnrolledSpeaker>, ClientError> {
        let mut speaker =
            wire::speaker_service_client::SpeakerServiceClient::new(self.channel.clone());
        let response = self.call(REQUEST_TIMEOUT, wire::ListSpeakersRequest {}, |request| {
            speaker.list(request)
        })?;
        Ok(response.try_into()?)
    }

    pub(crate) fn remove_speaker(&self, name: String) -> Result<(), ClientError> {
        let mut speaker =
            wire::speaker_service_client::SpeakerServiceClient::new(self.channel.clone());
        self.call(
            REQUEST_TIMEOUT,
            wire::RemoveSpeakerRequest { name },
            |request| speaker.remove(request),
        )?;
        Ok(())
    }

    pub(crate) fn set_owner(&self, name: String) -> Result<(), ClientError> {
        let mut speaker =
            wire::speaker_service_client::SpeakerServiceClient::new(self.channel.clone());
        self.call(REQUEST_TIMEOUT, wire::SetOwnerRequest { name }, |request| {
            speaker.set_owner(request)
        })?;
        Ok(())
    }

    pub(crate) fn system_transcription_stop(
        &self,
    ) -> Result<SystemTranscriptionStopped, ClientError> {
        let mut system_transcription =
            wire::system_transcription_service_client::SystemTranscriptionServiceClient::new(
                self.channel.clone(),
            );
        let response = self.call(
            SYSTEM_TRANSCRIPTION_STOP_TIMEOUT,
            wire::StopSystemTranscriptionRequest {},
            |request| system_transcription.stop(request),
        )?;
        Ok(response.into())
    }

    pub(crate) fn answer_session(
        &self,
        session_id: String,
        question_id: u32,
        answer: Answer,
    ) -> Result<(), ClientError> {
        let mut system_transcription =
            wire::system_transcription_service_client::SystemTranscriptionServiceClient::new(
                self.channel.clone(),
            );
        self.call(
            REQUEST_TIMEOUT,
            wire::AnswerSessionRequest {
                session_id,
                question_id,
                answer: wire::SessionAnswer::from(answer) as i32,
            },
            |request| system_transcription.answer_session(request),
        )?;
        Ok(())
    }

    pub(crate) fn set_session_microphone(
        &self,
        session_id: String,
        on: Option<bool>,
        delete_recorded: bool,
    ) -> Result<(), ClientError> {
        let mut system_transcription =
            wire::system_transcription_service_client::SystemTranscriptionServiceClient::new(
                self.channel.clone(),
            );
        self.call(
            REQUEST_TIMEOUT,
            wire::SetSessionMicrophoneRequest {
                session_id,
                on,
                delete_recorded,
            },
            |request| system_transcription.set_session_microphone(request),
        )?;
        Ok(())
    }

    pub fn system_transcription_status(&self) -> Result<SystemTranscriptionSnapshot, ClientError> {
        let mut system_transcription =
            wire::system_transcription_service_client::SystemTranscriptionServiceClient::new(
                self.channel.clone(),
            );
        let response = self.call(
            REQUEST_TIMEOUT,
            wire::GetSystemTranscriptionStatusRequest {},
            |request| system_transcription.get_status(request),
        )?;
        Ok(response.into())
    }

    /// The stream shares this client's runtime: the channel only makes
    /// progress on the runtime that built it.
    pub(crate) fn subscribe(&self) -> Result<EventStream, ClientError> {
        let mut events =
            wire::events_service_client::EventsServiceClient::new(self.channel.clone());
        // The deadline covers only establishing the stream. Events then
        // arrive whenever the user presses; patience is not an error.
        let response = self
            .runtime
            .block_on(with_deadline(
                REQUEST_TIMEOUT,
                events.subscribe(wire::SubscribeRequest {}),
            ))?
            .map_err(status_error)?;

        Ok(EventStream {
            stream: response.into_inner(),
            runtime: Arc::clone(&self.runtime),
        })
    }
}

/// The outcome is the first terminal message; a stage may still trail it.
/// The stream ending before one is the daemon going away mid-press. A stage
/// this build can't read is skipped, since only the outcome decides the press.
fn outcome_from(
    messages: impl IntoIterator<Item = Result<wire::StartDictationResponse, ClientError>>,
    mut observe: impl FnMut(&DictationStage),
) -> Result<DictationOutcome, ClientError> {
    use wire::start_dictation_response::Body;
    for message in messages {
        match message?.body {
            Some(Body::Progress(stage)) => match DictationStage::try_from(&stage) {
                Ok(stage) => observe(&stage),
                Err(error) => tracing::debug!(%error, "skipping an unrecognized stage"),
            },
            Some(Body::Result(result)) => {
                return Ok(DictationOutcome::Completed(result.into()));
            }
            Some(Body::StopAccepted(_)) => return Ok(DictationOutcome::StopAccepted),
            None => {
                return Err(protocol::ProtocolError::MissingBody("dictation response").into());
            }
        }
    }
    Err(ClientError::MalformedResponse(
        "the press ended without an outcome".to_owned(),
    ))
}

fn signed_in_from(
    messages: impl IntoIterator<Item = Result<wire::SignInAssistantResponse, ClientError>>,
    assistant_id: AssistantId,
    method: SignInMethod,
    mut progress: impl FnMut(SignInProgress),
) -> Result<CheckedAssistant, ClientError> {
    let malformed = |what: &str| ClientError::MalformedResponse(format!("the sign-in sent {what}"));
    let mut progressed = false;
    let mut checked = None;
    for message in messages {
        let Some(event) = message?.event else {
            continue;
        };
        if checked.is_some() {
            return Err(malformed("an event after its result"));
        }
        let offered = match protocol::SignInEvent::try_from(event)? {
            protocol::SignInEvent::Checked(assistant) => {
                if assistant.assistant_id != assistant_id {
                    return Err(malformed("another assistant"));
                }
                checked = Some(assistant);
                continue;
            }
            protocol::SignInEvent::Offered(offered) => offered,
        };
        let asked_for = matches!(
            (&offered, method),
            (SignInProgress::Link(_), SignInMethod::Browser)
                | (SignInProgress::DeviceCode { .. }, SignInMethod::DeviceCode)
        );
        if !asked_for || progressed {
            return Err(malformed("an offer it never asked for"));
        }
        progressed = true;
        // A link from an app that opens its own browser is dropped unseen:
        // nothing is left to open, and Aria has no checks for it.
        let opens_own_browser = aria_assistant::chat::AssistantKind::of(assistant_id)
            .command_line_app()
            .is_some_and(|app| app.browser == aria_assistant::chat::BrowserOpener::App);
        if matches!(offered, SignInProgress::Link(_)) && opens_own_browser {
            continue;
        }
        if !aria_assistant::chat::validate_offer(&offered, assistant_id) {
            return Err(malformed("an offer that fails its checks"));
        }
        progress(offered);
    }
    checked.ok_or_else(|| malformed("no result"))
}

struct DeadlineStream<'a, T> {
    stream: tonic::Streaming<T>,
    deadline: tokio::time::Instant,
    timeout: Duration,
    runtime: &'a ClientRuntime,
}

impl<T> Iterator for DeadlineStream<'_, T> {
    type Item = Result<T, ClientError>;

    fn next(&mut self) -> Option<Self::Item> {
        let next = self.runtime.block_on(async {
            tokio::time::timeout_at(self.deadline, self.stream.message()).await
        });
        match next {
            Ok(Ok(Some(message))) => Some(Ok(message)),
            Ok(Ok(None)) => None,
            Ok(Err(status)) => Some(Err(status_error(status))),
            Err(_elapsed) => Some(Err(ClientError::Timeout(self.timeout))),
        }
    }
}

/// A subscribed stream, yielding stages until the daemon closes it.
pub struct EventStream {
    // Declared before the runtime so it drops first.
    stream: tonic::Streaming<wire::Event>,
    runtime: Arc<ClientRuntime>,
}

impl Iterator for EventStream {
    type Item = Result<DaemonEvent, ClientError>;

    /// `None` is the daemon ending the stream; an error is a broken one.
    /// An event this build does not know is skipped, so a newer daemon's
    /// extra events do not end the stream.
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let event = match self.runtime.block_on(self.stream.message()) {
                Ok(Some(event)) => event,
                Ok(None) => return None,
                Err(status) => return Some(Err(status_error(status))),
            };
            if let Some(event) = decode_event(event) {
                return Some(event);
            }
        }
    }
}

/// One event from the daemon's stream, whichever capability announced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonEvent {
    Dictation(DictationStage),
    Chat(ChatStage),
    Speech(SpeechStage),
    SystemTranscription(SessionStage),
    Enrollment(EnrollmentStage),
    Settings(SettingsStatus),
}

/// A newer daemon's event kinds must not end the stream. An older daemon's
/// chat event must: without its assistant, the chat it answers would wait forever.
fn decode_event(event: wire::Event) -> Option<Result<DaemonEvent, ClientError>> {
    match event.payload {
        Some(
            wire::event::Payload::Caption(_)
            | wire::event::Payload::Ghost(_)
            | wire::event::Payload::RecordingCaret(_)
            | wire::event::Payload::Level(_)
            | wire::event::Payload::SystemAudioLevel(_)
            | wire::event::Payload::SessionMicrophoneLevel(_)
            | wire::event::Payload::CallAlert(_)
            | wire::event::Payload::SessionTranscript(_)
            | wire::event::Payload::Hotkey(_),
        ) => None,
        Some(wire::event::Payload::Dictation(event)) => match DictationStage::try_from(&event) {
            Ok(stage) => Some(Ok(DaemonEvent::Dictation(stage))),
            Err(error) => {
                tracing::debug!(%error, "skipping an unrecognized stage");
                None
            }
        },
        Some(wire::event::Payload::Chat(event)) => match ChatStage::try_from(&event) {
            Ok(stage) => Some(Ok(DaemonEvent::Chat(stage))),
            Err(
                error @ protocol::ProtocolError::InvalidEnum {
                    field: "assistant_id" | "step",
                    ..
                },
            ) => Some(Err(ClientError::MalformedResponse(format!(
                "{error}; restart the daemon"
            )))),
            Err(error) => {
                tracing::debug!(%error, "skipping an unrecognized stage");
                None
            }
        },
        Some(wire::event::Payload::Speaker(event)) => match EnrollmentStage::try_from(&event) {
            Ok(stage) => Some(Ok(DaemonEvent::Enrollment(stage))),
            Err(error) => {
                tracing::debug!(%error, "skipping an unrecognized stage");
                None
            }
        },
        Some(wire::event::Payload::Speech(event)) => match SpeechStage::try_from(&event) {
            Ok(stage) => Some(Ok(DaemonEvent::Speech(stage))),
            Err(error) => {
                tracing::debug!(%error, "skipping an unrecognized stage");
                None
            }
        },
        Some(wire::event::Payload::Settings(status)) => {
            Some(Ok(DaemonEvent::Settings(status.into())))
        }
        Some(wire::event::Payload::SystemTranscription(event)) => {
            match SessionStage::try_from(&event) {
                Ok(stage) => Some(Ok(DaemonEvent::SystemTranscription(stage))),
                Err(error) => {
                    tracing::debug!(%error, "skipping an unrecognized stage");
                    None
                }
            }
        }
        None => {
            tracing::debug!("skipping an unrecognized event payload");
            None
        }
    }
}

/// Enforces the deadline locally. Unary calls announce it too, through
/// [`DaemonClient::call`]; a stream's deadline covers only its opening.
async fn with_deadline<T>(
    deadline: Duration,
    call: impl std::future::Future<Output = T>,
) -> Result<T, ClientError> {
    tokio::time::timeout(deadline, call)
        .await
        .map_err(|_elapsed| ClientError::Timeout(deadline))
}

/// An Aria failure when the status details carry one, the transport's
/// category otherwise.
fn status_error(status: tonic::Status) -> ClientError {
    match protocol::rpc_failure(&status) {
        Some(failure) => ClientError::Rpc(failure),
        None => ClientError::Transport {
            kind: protocol::transport_failure(status.code()),
            message: status.message().to_owned(),
        },
    }
}

impl From<protocol::ProtocolError> for ClientError {
    fn from(error: protocol::ProtocolError) -> Self {
        Self::MalformedResponse(error.to_string())
    }
}

/// How the daemon's dictation status reads, as `DICTATION_HEALTH_SERVICE`
/// documents it.
fn speech_model_status(status: ServingStatus) -> Option<SpeechModelStatus> {
    match status {
        ServingStatus::Unknown => Some(SpeechModelStatus::Loading),
        ServingStatus::Serving => Some(SpeechModelStatus::Ready),
        ServingStatus::NotServing => Some(SpeechModelStatus::Failed),
        ServingStatus::ServiceUnknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aria_assistant::chat::AssistantReadiness;

    const CODEX_LINK: &str = "https://auth.openai.com/oauth/authorize?state=s&redirect_uri=http://127.0.0.1:1455/auth/callback";

    type SignInMessage = Result<wire::SignInAssistantResponse, ClientError>;

    fn sent(event: wire::sign_in_assistant_response::Event) -> SignInMessage {
        Ok(wire::SignInAssistantResponse { event: Some(event) })
    }

    fn link(url: &str) -> SignInMessage {
        sent(wire::sign_in_assistant_response::Event::Link(
            url.to_owned(),
        ))
    }

    fn code(user_code: &str) -> SignInMessage {
        sent(wire::sign_in_assistant_response::Event::DeviceCode(
            wire::SignInDeviceCode {
                verification_url: "https://auth.openai.com/codex/device".to_owned(),
                user_code: user_code.to_owned(),
            },
        ))
    }

    fn checked(assistant_id: AssistantId, status: wire::AssistantStatus) -> SignInMessage {
        sent(wire::sign_in_assistant_response::Event::Assistant(
            wire::Assistant {
                id: wire::AssistantId::from(assistant_id) as i32,
                name: assistant_id.display_name().to_owned(),
                status: status as i32,
                fix: String::new(),
                needs_model: false,
                kind: None,
            },
        ))
    }

    fn read(
        messages: Vec<SignInMessage>,
        assistant_id: AssistantId,
        method: SignInMethod,
    ) -> (Result<CheckedAssistant, ClientError>, Vec<SignInProgress>) {
        let mut offered = Vec::new();
        let result = signed_in_from(messages, assistant_id, method, |progress| {
            offered.push(progress);
        });
        (result, offered)
    }

    #[test]
    fn a_sign_in_hands_over_its_offer_then_ends_with_the_checked_assistant() {
        let codex = AssistantId::Codex;
        let ready = wire::AssistantStatus::Ready;

        let (browser, links) = read(
            vec![link(CODEX_LINK), checked(codex, ready)],
            codex,
            SignInMethod::Browser,
        );
        let (device, codes) = read(
            vec![
                Ok(wire::SignInAssistantResponse { event: None }),
                code("ABCD-1234"),
                checked(codex, wire::AssistantStatus::SignedOut),
                Ok(wire::SignInAssistantResponse { event: None }),
            ],
            codex,
            SignInMethod::DeviceCode,
        );
        let (claude, nothing) = read(
            vec![
                link("https://claude.ai/oauth/authorize?code=true"),
                checked(AssistantId::ClaudeCode, ready),
            ],
            AssistantId::ClaudeCode,
            SignInMethod::Browser,
        );

        assert_eq!(browser.unwrap().status, AssistantReadiness::Ready);
        assert_eq!(links, [SignInProgress::Link(CODEX_LINK.to_owned())]);
        assert_eq!(device.unwrap().status, AssistantReadiness::SignedOut);
        assert!(
            matches!(&codes[..], [SignInProgress::DeviceCode { user_code, .. }] if user_code == "ABCD-1234")
        );
        assert_eq!(claude.unwrap().assistant_id, AssistantId::ClaudeCode);
        assert!(nothing.is_empty());
    }

    #[test]
    fn an_offer_the_daemon_could_not_make_is_never_handed_over() {
        let codex = AssistantId::Codex;
        let ready = || checked(codex, wire::AssistantStatus::Ready);
        let browser = SignInMethod::Browser;
        let cases = [
            (
                vec![
                    link("https://evil.example/oauth/authorize?state=s"),
                    ready(),
                ],
                codex,
                browser,
            ),
            (vec![code("ABCD"), ready()], codex, browser),
        ];
        for (messages, assistant_id, method) in cases {
            let (result, offered) = read(messages, assistant_id, method);

            assert!(
                matches!(result, Err(ClientError::MalformedResponse(_))),
                "{result:?}"
            );
            assert!(offered.is_empty());
        }
    }

    #[test]
    fn a_stream_breaking_the_order_is_malformed() {
        let codex = AssistantId::Codex;
        let ready = || checked(codex, wire::AssistantStatus::Ready);
        for messages in [
            vec![],
            vec![link(CODEX_LINK), link(CODEX_LINK), ready()],
            vec![ready(), ready()],
            vec![checked(
                AssistantId::ClaudeCode,
                wire::AssistantStatus::Ready,
            )],
            vec![checked(codex, wire::AssistantStatus::Unspecified)],
        ] {
            let (result, _) = read(messages, codex, SignInMethod::Browser);

            assert!(
                matches!(result, Err(ClientError::MalformedResponse(_))),
                "{result:?}"
            );
        }
    }

    #[test]
    fn an_error_after_the_result_wins() {
        let codex = AssistantId::Codex;
        let (result, _) = read(
            vec![
                checked(codex, wire::AssistantStatus::Ready),
                Err(ClientError::Rpc(RpcFailure::new(
                    RpcErrorCode::Internal,
                    "taken back",
                ))),
            ],
            codex,
            SignInMethod::Browser,
        );

        assert!(matches!(
            result,
            Err(ClientError::Rpc(RpcFailure {
                code: RpcErrorCode::Internal,
                ..
            }))
        ));
    }

    #[test]
    fn the_dictation_status_reads_as_the_speech_model_status() {
        assert_eq!(
            speech_model_status(ServingStatus::Unknown),
            Some(SpeechModelStatus::Loading)
        );
        assert_eq!(
            speech_model_status(ServingStatus::Serving),
            Some(SpeechModelStatus::Ready)
        );
        assert_eq!(
            speech_model_status(ServingStatus::NotServing),
            Some(SpeechModelStatus::Failed)
        );
        assert_eq!(speech_model_status(ServingStatus::ServiceUnknown), None);
    }
    #[test]
    fn captions_do_not_become_cli_stages() {
        let event = wire::Event {
            payload: Some(wire::event::Payload::Caption(wire::CaptionSnapshot {
                recording_id: 42,
                finalized: "hello".to_owned(),
                provisional: "world".to_owned(),
                ended: false,
            })),
        };
        assert!(decode_event(event).is_none());
    }

    #[test]
    fn a_readiness_rejection_is_not_transient() {
        let error = status_error(crate::ipc::protocol::failure_status(RpcFailure::new(
            RpcErrorCode::InvalidRequest,
            "malformed request",
        )));

        assert!(!error.is_transient_readiness_failure());
    }

    #[test]
    fn an_unreachable_daemon_is_a_transient_readiness_failure() {
        let error = status_error(tonic::Status::unavailable("connection refused"));

        assert!(error.is_transient_readiness_failure());
        assert!(ClientError::NotServing.is_transient_readiness_failure());
        assert!(ClientError::Timeout(READINESS_TIMEOUT).is_transient_readiness_failure());
    }

    // An unknown payload decodes as empty; ending the stream on one would
    // kill every older `aria events` process.
    #[test]
    fn an_unknown_event_payload_is_skipped_not_fatal() {
        assert!(decode_event(wire::Event { payload: None }).is_none());
        assert!(matches!(
            decode_event(wire::Event::from(DictationStage::Recording {
                id: RecordingId(1),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: aria_settings::DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::Deliver
            })),
            Some(Ok(DaemonEvent::Dictation(DictationStage::Recording {
                id: RecordingId(1),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: aria_settings::DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::Deliver
            })))
        ));
        assert!(matches!(
            decode_event(wire::Event::from(SpeechStage::Speaking)),
            Some(Ok(DaemonEvent::Speech(SpeechStage::Speaking)))
        ));
    }

    // Skipping an invalid chat event would leave its chat waiting forever.
    #[test]
    fn a_chat_event_without_an_assistant_ends_the_stream_loudly() {
        let stale = wire::Event {
            payload: Some(wire::event::Payload::Chat(wire::ChatEvent {
                stage: wire::ChatStage::Working as i32,
                step: wire::ChatStep::Thinking as i32,
                ticket: 1,
                ..Default::default()
            })),
        };

        assert!(matches!(
            decode_event(stale),
            Some(Err(ClientError::MalformedResponse(message))) if message.contains("restart")
        ));
    }

    #[test]
    fn a_press_reports_its_stages_then_its_outcome() {
        let messages = [
            Ok(wire::StartDictationResponse::from(
                DictationStage::Recording {
                    id: RecordingId(3),
                    origin: aria_voice::dictation::RecordingOrigin::Local,
                    delivery: aria_settings::DeliveryMode::Complete,
                    route: aria_voice::dictation::TranscriptRoute::Deliver,
                },
            )),
            Ok(wire::StartDictationResponse::from(
                DictationStage::Transcribing,
            )),
            Ok(wire::StartDictationResponse::from(
                DictationOutcome::Completed(aria_voice::dictation::DictationResult {
                    text: "heard".to_owned(),
                    own_voice: false,
                }),
            )),
            Ok(wire::StartDictationResponse::from(
                DictationStage::Delivered {
                    outcome: None,
                    words: 0,
                },
            )),
        ];
        let mut seen = Vec::new();

        let outcome = outcome_from(messages, |stage| seen.push(stage.clone()));

        assert_eq!(
            seen,
            [
                DictationStage::Recording {
                    id: RecordingId(3),
                    origin: aria_voice::dictation::RecordingOrigin::Local,
                    delivery: aria_settings::DeliveryMode::Complete,
                    route: aria_voice::dictation::TranscriptRoute::Deliver
                },
                DictationStage::Transcribing
            ]
        );
        assert!(
            matches!(outcome, Ok(DictationOutcome::Completed(result)) if result.text == "heard")
        );
    }

    #[test]
    fn a_stage_this_build_cant_read_leaves_the_outcome_standing() {
        let unread = wire::StartDictationResponse {
            body: Some(wire::start_dictation_response::Body::Progress(
                wire::DictationEvent {
                    stage: wire::DictationStage::Recording as i32,
                    recording_id: 3,
                    ..Default::default()
                },
            )),
        };
        let messages = [
            Ok(unread),
            Ok(wire::StartDictationResponse::from(
                DictationOutcome::StopAccepted,
            )),
        ];
        let mut seen = Vec::new();

        let outcome = outcome_from(messages, |stage| seen.push(stage.clone()));

        assert!(matches!(outcome, Ok(DictationOutcome::StopAccepted)));
        assert!(seen.is_empty());
    }

    #[test]
    fn a_press_that_ends_without_an_outcome_is_an_error() {
        let messages = [Ok(wire::StartDictationResponse::from(
            DictationStage::Recording {
                id: RecordingId(3),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: aria_settings::DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::Deliver,
            },
        ))];

        assert!(matches!(
            outcome_from(messages, |_stage| {}),
            Err(ClientError::MalformedResponse(..))
        ));
    }

    #[test]
    fn a_failed_press_surfaces_its_status() {
        let messages = [
            Ok(wire::StartDictationResponse::from(
                DictationStage::Recording {
                    id: RecordingId(3),
                    origin: aria_voice::dictation::RecordingOrigin::Local,
                    delivery: aria_settings::DeliveryMode::Complete,
                    route: aria_voice::dictation::TranscriptRoute::Deliver,
                },
            )),
            Err(ClientError::NotServing),
        ];

        assert!(matches!(
            outcome_from(messages, |_stage| {}),
            Err(ClientError::NotServing)
        ));
    }

    #[test]
    fn delivery_target_change_is_preserved_for_clients() {
        let error = status_error(crate::ipc::protocol::failure_status(RpcFailure::new(
            RpcErrorCode::DeliveryTargetChanged,
            "test RPC error",
        )));

        assert!(matches!(
            error,
            ClientError::Rpc(RpcFailure {
                code: RpcErrorCode::DeliveryTargetChanged,
                ..
            })
        ));
    }

    #[test]
    fn an_rpc_error_displays_its_failure_unchanged() {
        let named = ClientError::Rpc(RpcFailure::new(
            RpcErrorCode::DeliveryTargetChanged,
            "the window changed".to_owned(),
        ));

        assert_eq!(named.to_string(), "the window changed");
    }
}
