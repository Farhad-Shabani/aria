//! The chat service: one prompt to an assistant, answered with a ticket; the
//! reply follows on the event stream.

use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use tokio::sync::{mpsc, watch};
use tokio_stream::Stream;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;
use tonic::{Request, Response, Status};

use super::super::chat::ChatError;
use crate::ipc::wire;
use aria_assistant::chat::{
    AskCall, DeliverCall, PromptCall, SignInMethod, SignInProgress, Ticket,
};
use aria_assistant::prompts::{PromptDraft, PromptSource};
use aria_settings::config::AssistantId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{ChatKey, ChatName, PromptId};

use super::super::chat::{ChatHandle, ChatRuntime};
use super::super::host::DaemonLifetime;
use super::super::server::ActivityGuard;
use super::super::system_transcription::{CallNotes, NoteStart};
use super::super::tasks::RuntimeTasks;
use super::invalid_request;

// Holds at most one offer plus the final result so `try_send` never blocks on a slow client.
const SIGN_IN_EVENTS: usize = 2;

const STOPPING_SIGN_IN_WAIT: Duration = Duration::from_secs(3);

pub(in crate::daemon) struct ChatRpc {
    chat: ChatHandle,
    /// Resolving reads the disk and starts no assistant, so it answers here
    /// rather than queueing behind a running chat.
    runtime: Arc<ChatRuntime>,
    notes: Arc<CallNotes>,
    lifetime: DaemonLifetime,
    shutdown: CancellationToken,
    jobs: TaskTracker,
    sign_ins: SignIns,
}

impl ChatRpc {
    pub(in crate::daemon) fn new(
        chat: ChatHandle,
        runtime: Arc<ChatRuntime>,
        notes: Arc<CallNotes>,
        lifetime: DaemonLifetime,
        tasks: &RuntimeTasks,
    ) -> Self {
        Self {
            chat,
            runtime,
            notes,
            lifetime,
            shutdown: tasks.cancellation(),
            jobs: tasks.tracker(),
            sign_ins: SignIns::default(),
        }
    }
}

/// The sign-in this daemon runs, if one is. A daemon runs one at a time: the
/// CLIs' callback ports and credential stores are shared, so a second one is
/// refused rather than queued.
#[derive(Default)]
struct SignIns(Arc<watch::Sender<Option<SignIn>>>);

struct SignIn {
    assistant_id: AssistantId,
    cancellation: CancellationToken,
}

impl SignIns {
    fn admit(
        &self,
        assistant_id: AssistantId,
        cancellation: &CancellationToken,
    ) -> Option<SignInPermit> {
        let admitted = self.0.send_if_modified(|running| {
            if running.is_some() {
                return false;
            }
            *running = Some(SignIn {
                assistant_id,
                cancellation: cancellation.clone(),
            });
            true
        });
        admitted.then(|| SignInPermit(Arc::clone(&self.0)))
    }

    // A check after a hang-up can arrive on another connection before the
    // daemon sees the hang-up. Every check waits out a cancelled sign-in. A
    // `wait_for_sign_in` check also waits out one not yet cancelled.
    async fn is_signing_in(
        &self,
        assistant_id: AssistantId,
        wait_for_sign_in: bool,
        shutdown: &CancellationToken,
    ) -> bool {
        let mut running = self.0.subscribe();
        let settled = running.wait_for(|running| match running {
            Some(sign_in) if sign_in.assistant_id == assistant_id => {
                !wait_for_sign_in && !sign_in.cancellation.is_cancelled()
            }
            Some(_) | None => true,
        });
        tokio::select! {
            settled = tokio::time::timeout(STOPPING_SIGN_IN_WAIT, settled) => match settled {
                Ok(Ok(running)) => running
                    .as_ref()
                    .is_some_and(|sign_in| sign_in.assistant_id == assistant_id),
                Ok(Err(_)) | Err(_) => true,
            },
            () = shutdown.cancelled() => true,
        }
    }
}

struct SignInPermit(Arc<watch::Sender<Option<SignIn>>>);

impl Drop for SignInPermit {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

pub(in crate::daemon) struct ChatStream<T> {
    events: mpsc::Receiver<Result<T, Status>>,
    _cancel_on_drop: DropGuard,
}

impl<T> Stream for ChatStream<T> {
    type Item = Result<T, Status>;

    fn poll_next(
        mut self: Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.events.poll_recv(context)
    }
}

#[tonic::async_trait]
impl wire::chat_service_server::ChatService for ChatRpc {
    async fn list_assistants(
        &self,
        request: Request<wire::ListAssistantsRequest>,
    ) -> Result<Response<wire::ListAssistantsResponse>, Status> {
        const METHOD: &str = "ChatService/ListAssistants";
        let runtime = Arc::clone(&self.runtime);
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let ids = request.into_inner().assistant_ids();
        let assistants = super::blocking(METHOD, move || runtime.assistants(ids, &cancel)).await?;
        super::served(METHOD);
        Ok(Response::new(assistants.into()))
    }

    async fn list_chat_skills(
        &self,
        _request: Request<wire::ListChatSkillsRequest>,
    ) -> Result<Response<wire::ListChatSkillsResponse>, Status> {
        const METHOD: &str = "ChatService/ListChatSkills";
        self.require_persistent(METHOD)?;
        let runtime = Arc::clone(&self.runtime);
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let skills = super::blocking(METHOD, move || runtime.chat_skills(&cancel))
            .await?
            .map_err(|error| {
                super::failed(METHOD, RpcFailure::new((&error).into(), error.to_string()))
            })?;
        super::served(METHOD);
        Ok(Response::new(skills.into()))
    }

    type ListModelCatalogStream = ChatStream<wire::ListModelCatalogResponse>;

    async fn list_model_catalog(
        &self,
        mut request: Request<wire::ListModelCatalogRequest>,
    ) -> Result<Response<Self::ListModelCatalogStream>, Status> {
        const METHOD: &str = "ChatService/ListModelCatalog";
        let activity = Arc::new(ActivityGuard::take(&mut request));
        let cancellation = self.shutdown.child_token();
        let (events, receiver) = mpsc::channel(AssistantId::ALL.len());
        for id in request.into_inner().assistant_ids() {
            let activity = Arc::clone(&activity);
            let runtime = Arc::clone(&self.runtime);
            let events = events.clone();
            let cancellation = cancellation.clone();
            self.jobs.spawn(async move {
                let _activity = activity;
                let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
                let group = super::blocking(METHOD, move || runtime.model_group(id, &cancel))
                    .await
                    .and_then(|group| group.map_err(|error| super::failed(METHOD, &error)));
                let _ = events.send(group.map(Into::into)).await;
            });
        }
        Ok(Response::new(ChatStream {
            events: receiver,
            _cancel_on_drop: cancellation.drop_guard(),
        }))
    }

    async fn list_models(
        &self,
        request: Request<wire::ListAssistantModelsRequest>,
    ) -> Result<Response<wire::ListAssistantModelsResponse>, Status> {
        const METHOD: &str = "ChatService/ListModels";
        let assistant_id = AssistantId::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let runtime = Arc::clone(&self.runtime);
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let models = super::blocking(METHOD, move || runtime.models(assistant_id, &cancel))
            .await?
            .map_err(|error| super::failed(METHOD, &ChatError::Assistant(error)))?;
        super::served(METHOD);
        Ok(Response::new(models.into()))
    }

    async fn check_assistant(
        &self,
        request: Request<wire::CheckAssistantRequest>,
    ) -> Result<Response<wire::CheckAssistantResponse>, Status> {
        const METHOD: &str = "ChatService/CheckAssistant";
        let (assistant_id, wait_for_sign_in) =
            <(AssistantId, bool)>::try_from(request.into_inner())
                .map_err(|error| invalid_request(METHOD, &error))?;
        // A check during a sign-in is refused. The status is changing, and
        // the sign-in ends with a fresh check.
        if self
            .sign_ins
            .is_signing_in(assistant_id, wait_for_sign_in, &self.shutdown)
            .await
        {
            return Err(super::failed(METHOD, &ChatError::SigningIn));
        }
        let runtime = Arc::clone(&self.runtime);
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let status =
            super::blocking(METHOD, move || runtime.check_ready(assistant_id, &cancel)).await?;
        super::served(METHOD);
        Ok(Response::new((assistant_id, status).into()))
    }

    async fn find_model_servers(
        &self,
        _request: Request<wire::FindModelServersRequest>,
    ) -> Result<Response<wire::FindModelServersResponse>, Status> {
        const METHOD: &str = "ChatService/FindModelServers";
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let servers = super::blocking(METHOD, move || {
            aria_assistant::chat::find_model_servers(&cancel)
        })
        .await?
        .map_err(|error| super::failed(METHOD, &ChatError::Assistant(error)))?;
        super::served(METHOD);
        Ok(Response::new(servers.into()))
    }

    type SignInStream = ChatStream<wire::SignInAssistantResponse>;

    async fn sign_in(
        &self,
        mut request: Request<wire::SignInAssistantRequest>,
    ) -> Result<Response<Self::SignInStream>, Status> {
        const METHOD: &str = "ChatService/SignIn";
        // Kept by the worker: an on-demand daemon otherwise sees the
        // handler return and shuts down while the user approves.
        let activity = ActivityGuard::take(&mut request);
        if activity.is_none() {
            tracing::warn!(
                method = METHOD,
                "no activity guard; an on-demand daemon may idle out"
            );
        }
        let (assistant_id, method) = <(AssistantId, SignInMethod)>::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let cancellation = self.shutdown.child_token();
        let permit = self
            .sign_ins
            .admit(assistant_id, &cancellation)
            .ok_or_else(|| super::failed(METHOD, &ChatError::SignInRunning))?;

        let (events, receiver) = mpsc::channel(SIGN_IN_EVENTS);
        let stream = ChatStream {
            events: receiver,
            _cancel_on_drop: cancellation.clone().drop_guard(),
        };
        let runtime = Arc::clone(&self.runtime);
        // Both guards stay until the CLI is stopped, even after a hang-up:
        // the next sign-in must not race this one's cleanup.
        self.jobs.spawn(async move {
            let _activity = activity;
            let progress_events = events.clone();
            let signed_in = super::blocking(METHOD, move || {
                let cancel = CancelToken::from_fn({
                    let cancellation = cancellation.clone();
                    move || cancellation.is_cancelled()
                });
                // The CLI never waits on the client. A client that is gone,
                // or whose buffer is full, can't finish this sign-in.
                let mut progress = |progress: SignInProgress| {
                    if progress_events.try_send(Ok(progress.into())).is_err() {
                        cancellation.cancel();
                    }
                };
                runtime.sign_in(assistant_id, method, &cancel, &mut progress)
            })
            .await;
            // Before the answer, so a client that has it can sign in again.
            drop(permit);
            let message = match signed_in {
                Ok(Ok(status)) => {
                    super::served(METHOD);
                    Ok((assistant_id, status).into())
                }
                Ok(Err(error)) => Err(super::failed(METHOD, &ChatError::SignIn(error))),
                Err(panicked) => Err(panicked),
            };
            let _ = events.send(message).await;
        });
        Ok(Response::new(stream))
    }

    async fn ask(
        &self,
        request: Request<wire::AskRequest>,
    ) -> Result<Response<wire::AskResponse>, Status> {
        const METHOD: &str = "ChatService/Ask";
        self.require_persistent(METHOD)?;
        let call = AskCall::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;

        let runtime = Arc::clone(&self.runtime);
        let cancellation = self.shutdown.child_token();
        let _cancel_on_drop = cancellation.clone().drop_guard();
        let cancel = CancelToken::from_fn(move || cancellation.is_cancelled());
        let request = super::blocking(METHOD, move || runtime.prepare_ask_with(call, &cancel))
            .await?
            .map_err(|error| match error {
                ChatError::Instructions(_) => super::failed(
                    METHOD,
                    RpcFailure::new((&error).into(), "the selected prompt could not be read"),
                ),
                _ => super::failed(METHOD, &error),
            })?;
        match self.chat.ask(request).await {
            Ok((ticket, chat)) => {
                tracing::info!(method = METHOD, status = "ok", %ticket, "request served");
                Ok(Response::new((ticket, chat).into()))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn cancel(
        &self,
        request: Request<wire::CancelAskRequest>,
    ) -> Result<Response<wire::CancelAskResponse>, Status> {
        const METHOD: &str = "ChatService/Cancel";
        self.require_persistent(METHOD)?;
        let ticket = Ticket::from(request.into_inner());

        match self.chat.cancel(ticket).await {
            Ok(was_pending) => {
                tracing::info!(method = METHOD, status = "ok", %ticket, was_pending, "request served");
                Ok(Response::new(wire::CancelAskResponse { was_pending }))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }

    async fn list_pending_asks(
        &self,
        request: Request<wire::ListPendingAsksRequest>,
    ) -> Result<Response<wire::ListPendingAsksResponse>, Status> {
        const METHOD: &str = "ChatService/ListPendingAsks";
        self.require_persistent(METHOD)?;
        let chat = ChatKey::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let asks = self
            .chat
            .pending(&chat)
            .await
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(asks.into()))
    }

    async fn cancel_chat(
        &self,
        request: Request<wire::CancelChatRequest>,
    ) -> Result<Response<wire::CancelChatResponse>, Status> {
        const METHOD: &str = "ChatService/CancelChat";
        self.require_persistent(METHOD)?;
        let chat = ChatKey::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let cancelled_count = self
            .chat
            .cancel_chat(&chat)
            .await
            .map_err(|error| super::failed(METHOD, &error))?;
        tracing::info!(
            method = METHOD,
            status = "ok",
            cancelled_count,
            "request served"
        );
        Ok(Response::new(wire::CancelChatResponse { cancelled_count }))
    }

    async fn delete_chat(
        &self,
        request: Request<wire::DeleteChatRequest>,
    ) -> Result<Response<wire::DeleteChatResponse>, Status> {
        const METHOD: &str = "ChatService/DeleteChat";
        let chat = ChatKey::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let deleted = self
            .chat
            .delete_chat(chat)
            .await
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(wire::DeleteChatResponse { deleted }))
    }

    async fn rename_chat(
        &self,
        request: Request<wire::RenameChatRequest>,
    ) -> Result<Response<wire::RenameChatResponse>, Status> {
        const METHOD: &str = "ChatService/RenameChat";
        let (chat, name) = <(ChatKey, ChatName)>::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let renamed = self
            .chat
            .rename_chat(chat, name)
            .await
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(renamed.into()))
    }

    async fn run_prompt(
        &self,
        request: Request<wire::RunPromptRequest>,
    ) -> Result<Response<wire::AskResponse>, Status> {
        const METHOD: &str = "ChatService/RunPrompt";
        self.require_persistent(METHOD)?;
        let call = PromptCall::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let begun = super::blocking(METHOD, {
            let (notes, runtime) = (Arc::clone(&self.notes), Arc::clone(&self.runtime));
            move || notes.run_prompt(call, &runtime)
        })
        .await?
        .map_err(|error| super::failed(METHOD, error))?;
        let ticket = match begun {
            NoteStart::Before(ticket) => ticket,
            NoteStart::Now(job) => self
                .chat
                .run_prompt(*job)
                .await
                .map_err(|error| super::failed(METHOD, &error))?,
        };
        tracing::info!(method = METHOD, status = "ok", %ticket, "request served");
        Ok(Response::new(ticket.into()))
    }

    async fn list_owed_notes(
        &self,
        _request: Request<wire::ListOwedNotesRequest>,
    ) -> Result<Response<wire::ListOwedNotesResponse>, Status> {
        const METHOD: &str = "ChatService/ListOwedNotes";
        let notes = Arc::clone(&self.notes);
        let owed = super::blocking(METHOD, move || notes.owed())
            .await?
            .map_err(|failure| super::failed(METHOD, failure))?;
        super::served(METHOD);
        Ok(Response::new(owed.into()))
    }

    async fn write_note(
        &self,
        request: Request<wire::WriteNoteRequest>,
    ) -> Result<Response<wire::WriteNoteResponse>, Status> {
        const METHOD: &str = "ChatService/WriteNote";
        self.require_persistent(METHOD)?;
        let (session, assistant_id): (String, _) = request
            .into_inner()
            .try_into()
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let begun = super::blocking(METHOD, {
            let (notes, runtime) = (Arc::clone(&self.notes), Arc::clone(&self.runtime));
            move || match assistant_id {
                Some(assistant_id) => notes.begin(&session, assistant_id, &runtime),
                None => notes.join(&session).map(NoteStart::Before),
            }
        })
        .await?
        .map_err(|failure| super::failed(METHOD, failure))?;
        let ticket = match begun {
            NoteStart::Before(ticket) => ticket,
            NoteStart::Now(job) => self
                .chat
                .run_prompt(*job)
                .await
                .map_err(|error| super::failed(METHOD, &error))?,
        };
        tracing::info!(method = METHOD, status = "ok", %ticket, "request served");
        Ok(Response::new(wire::WriteNoteResponse { ticket: ticket.0 }))
    }

    async fn cancel_note(
        &self,
        request: Request<wire::CancelNoteRequest>,
    ) -> Result<Response<wire::CancelNoteResponse>, Status> {
        const METHOD: &str = "ChatService/CancelNote";
        let session = request.into_inner().session_id;
        let notes = Arc::clone(&self.notes);
        super::blocking(METHOD, move || notes.cancel(&session))
            .await?
            .map_err(|failure| super::failed(METHOD, failure))?;
        super::served(METHOD);
        Ok(Response::new(wire::CancelNoteResponse {}))
    }

    async fn save_prompt(
        &self,
        request: Request<wire::SavePromptRequest>,
    ) -> Result<Response<wire::SavePromptResponse>, Status> {
        const METHOD: &str = "ChatService/SavePrompt";
        let draft = PromptDraft::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let runtime = Arc::clone(&self.runtime);
        let prompt = super::blocking(METHOD, move || runtime.save_prompt(draft))
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new((&prompt).into()))
    }

    async fn remove_prompt(
        &self,
        request: Request<wire::RemovePromptRequest>,
    ) -> Result<Response<wire::RemovePromptResponse>, Status> {
        const METHOD: &str = "ChatService/RemovePrompt";
        let id = PromptId::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let runtime = Arc::clone(&self.runtime);
        let removed = super::blocking(METHOD, move || runtime.remove_prompt(&id))
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new((&removed).into()))
    }

    async fn get_prompt(
        &self,
        request: Request<wire::GetPromptRequest>,
    ) -> Result<Response<wire::GetPromptResponse>, Status> {
        const METHOD: &str = "ChatService/GetPrompt";
        let source = PromptSource::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let runtime = Arc::clone(&self.runtime);
        let contents = super::blocking(METHOD, move || runtime.prompt_contents(source))
            .await?
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(contents.into()))
    }

    async fn deliver(
        &self,
        request: Request<wire::DeliverRequest>,
    ) -> Result<Response<wire::DeliverResponse>, Status> {
        const METHOD: &str = "ChatService/Deliver";
        let call = DeliverCall::try_from(request.into_inner())
            .map_err(|error| invalid_request(METHOD, &error))?;
        let outcome = self
            .chat
            .deliver(call)
            .await
            .map_err(|error| super::failed(METHOD, &error))?;
        super::served(METHOD);
        Ok(Response::new(outcome.into()))
    }

    async fn resolve(
        &self,
        _request: Request<wire::ResolveChatTargetRequest>,
    ) -> Result<Response<wire::ResolveChatTargetResponse>, Status> {
        const METHOD: &str = "ChatService/Resolve";
        self.require_persistent(METHOD)?;
        let runtime = Arc::clone(&self.runtime);
        let resolved = super::blocking(METHOD, move || runtime.resolve_target()).await?;

        match resolved {
            Ok(target) => {
                super::served(METHOD);
                Ok(Response::new(target.into()))
            }
            Err(error) => Err(super::failed(METHOD, &error)),
        }
    }
}

impl ChatRpc {
    /// A ticketed chat outlives its RPC, and an on-demand daemon does not
    /// outlive the request that started it.
    fn require_persistent(&self, method: &'static str) -> Result<(), Status> {
        if self.lifetime == DaemonLifetime::OnDemand {
            return Err(super::failed(
                method,
                RpcFailure::new(
                    RpcErrorCode::Unsupported,
                    "chat needs the persistent aria daemon; start `aria daemon`",
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use aria_platform::delivery::DeliveryOutcome;
    use tokio_stream::StreamExt;

    use super::*;
    use aria_assistant::chat::{AssistantError, AssistantReadiness, AssistantStatus, SignInError};

    use crate::daemon::chat::{AssistantOverrides, Log, logging_assistants, runtime_with};
    use crate::daemon::session::STARTUP_TIMEOUT;
    use crate::daemon::system_transcription::ended_call;
    use crate::daemon::tasks::Supervised;
    use crate::daemon::testing::{HostedDaemon, client_runtime, code};
    use crate::ipc::wire::chat_service_server::ChatService;
    use crate::ipc::wire::sign_in_assistant_response::Event;

    fn serving(
        chat: ChatHandle,
        runtime: &Arc<ChatRuntime>,
        lifetime: DaemonLifetime,
        tasks: &RuntimeTasks,
    ) -> ChatRpc {
        let notes = runtime.call_notes();
        ChatRpc::new(chat, Arc::clone(runtime), notes, lifetime, tasks)
    }

    fn rpc(directory: &Path, lifetime: DaemonLifetime) -> (Arc<ChatRuntime>, ChatRpc) {
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(directory, logging_assistants(&log));
        let runtime = Arc::new(runtime);
        let (handle, _actor) = crate::daemon::chat::channel(Arc::clone(&runtime));
        let rpc = serving(handle, &runtime, lifetime, &RuntimeTasks::new());
        (runtime, rpc)
    }

    struct Harness {
        rpc: ChatRpc,
        shutdown: tokio_util::sync::CancellationToken,
        actor: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        async fn stop(self) {
            self.shutdown.cancel();
            self.actor.await.expect("the actor drains");
        }
    }

    fn harness(runtime: ChatRuntime, lifetime: DaemonLifetime) -> Harness {
        let runtime = Arc::new(runtime);
        let (handle, actor) = crate::daemon::chat::channel(Arc::clone(&runtime));
        let tasks = RuntimeTasks::new();
        let shutdown = tasks.cancellation();
        let actor = tokio::spawn(actor.run(shutdown.clone()));
        let rpc = serving(handle, &runtime, lifetime, &tasks);
        Harness {
            rpc,
            shutdown,
            actor,
        }
    }

    fn discovering(
        directory: &Path,
    ) -> (Harness, tokio::sync::mpsc::UnboundedReceiver<CancelToken>) {
        let (started, observed) = tokio::sync::mpsc::unbounded_channel();
        let log = Arc::new(Mutex::new(Log::default()));
        let (mut runtime, _events) = runtime_with(directory, logging_assistants(&log));
        runtime.assistant_overrides.as_mut().unwrap().models = Box::new(move |_, cancel| {
            started.send(cancel.clone()).expect("discovery started");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(AssistantError::Cancelled)
        });
        (harness(runtime, DaemonLifetime::Persistent), observed)
    }

    fn save_request(id: Option<&str>, instructions: &str) -> wire::SavePromptRequest {
        wire::SavePromptRequest {
            id: id.map(str::to_owned),
            name: Some("Summary".to_owned()),
            kind: wire::PromptKind::Compose as i32,
            file: None,
            instructions: Some(instructions.to_owned()),
            expected: None,
        }
    }

    #[tokio::test]
    async fn a_saved_prompt_reaches_the_settings_cache_at_once() {
        let directory = tempfile::tempdir().expect("test directory");
        let (runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);
        let status = runtime.cache().status();

        let saved = rpc
            .save_prompt(tonic::Request::new(save_request(None, "Three bullets.")))
            .await
            .expect("saves")
            .into_inner();

        assert!(status.has_changed().expect("the cache is open"));
        let prompts = runtime
            .settings()
            .snapshot()
            .expect("snapshot")
            .settings
            .prompts;
        let stored = prompts.find(&saved.id).expect("the cache holds it");
        assert_eq!(stored.file(), Path::new(&saved.file));
        assert_eq!(
            std::fs::read_to_string(&saved.file).expect("the file"),
            "Three bullets."
        );

        let refused = rpc
            .save_prompt(tonic::Request::new(save_request(
                Some("gone"),
                "Three bullets.",
            )))
            .await
            .expect_err("no prompt has that ID");
        assert_eq!(code(&refused), RpcErrorCode::PromptMissing);
    }

    #[tokio::test]
    async fn a_save_over_text_the_client_never_read_is_refused() {
        let directory = tempfile::tempdir().expect("test directory");
        let (_runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);
        let saved = rpc
            .save_prompt(tonic::Request::new(save_request(None, "Three bullets.")))
            .await
            .expect("saves")
            .into_inner();
        let read = rpc
            .get_prompt(tonic::Request::new(wire::GetPromptRequest {
                source: Some(wire::get_prompt_request::Source::File(saved.file.clone())),
            }))
            .await
            .expect("reads")
            .into_inner();
        let Some(wire::get_prompt_response::Contents::Instructions(text)) = read.contents else {
            panic!("the file is there: {read:?}");
        };
        std::fs::write(&saved.file, "Four bullets.").expect("another editor saves");

        let refused = rpc
            .save_prompt(tonic::Request::new(wire::SavePromptRequest {
                expected: Some(wire::save_prompt_request::Expected::ExpectedInstructions(
                    text,
                )),
                ..save_request(Some(&saved.id), "Two bullets.")
            }))
            .await
            .expect_err("the file changed");

        assert_eq!(code(&refused), RpcErrorCode::PromptChanged);
        assert_eq!(
            std::fs::read_to_string(&saved.file).expect("the file"),
            "Four bullets."
        );
    }

    #[tokio::test]
    async fn an_on_demand_daemon_types_saved_text() {
        let directory = tempfile::tempdir().expect("test directory");
        let (mut runtime, _events) =
            runtime_with(directory.path(), logging_assistants(&Arc::default()));
        runtime.assistant_overrides.as_mut().unwrap().deliver =
            Some(Box::new(|_call, _cancel| Ok(DeliveryOutcome::Copied)));
        let harness = harness(runtime, DaemonLifetime::OnDemand);

        let delivered = harness
            .rpc
            .deliver(tonic::Request::new(wire::DeliverRequest {
                text: "Polished.".to_owned(),
                application_id: String::new(),
                output_mode: wire::OutputMode::InsertOrCopy.into(),
            }))
            .await
            .expect("the call waits for its own answer")
            .into_inner();

        assert_eq!(delivered.outcome(), wire::DeliveryOutcome::Copied);
        harness.stop().await;
    }

    #[tokio::test]
    async fn the_skill_list_follows_the_saved_assistant_and_local_has_none() {
        let home = tempfile::tempdir().unwrap();
        let (runtime, rpc) = rpc(home.path(), DaemonLifetime::Persistent);
        let skill = home.path().join(".agents/skills/draft");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\ndescription: Draft a note\n---\nWrite a draft.",
        )
        .unwrap();
        for (id, expected, names) in [
            (
                AssistantId::Antigravity,
                wire::AssistantId::Antigravity,
                vec!["draft"],
            ),
            (
                AssistantId::LocalModel,
                wire::AssistantId::LocalModel,
                vec![],
            ),
        ] {
            runtime
                .settings()
                .modify(aria_settings::SettingsPatch {
                    assistant_id: Some(id),
                    ..Default::default()
                })
                .unwrap();
            let response = rpc
                .list_chat_skills(Request::new(wire::ListChatSkillsRequest {}))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(response.assistant_id, expected as i32);
            assert_eq!(response.names, names);
        }
    }

    #[tokio::test]
    async fn an_unreadable_guide_reveals_no_prompt_path_and_starts_no_chat() {
        let home = tempfile::tempdir().unwrap();
        let (_runtime, rpc) = rpc(home.path(), DaemonLifetime::Persistent);
        let saved = rpc
            .save_prompt(Request::new(save_request(None, "Three bullets.")))
            .await
            .unwrap()
            .into_inner();
        std::fs::write(&saved.file, "").unwrap();
        let status = rpc
            .ask(Request::new(wire::AskRequest {
                text: "Summarize this".to_owned(),
                assistant_id: wire::AssistantId::ClaudeCode.into(),
                chat: Some(wire::ask_request::Chat::Guided(wire::GuidedChat {
                    workdir: home.path().to_string_lossy().into_owned(),
                    guide: Some(wire::guided_chat::Guide::PromptId(saved.id)),
                })),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(code(&status), RpcErrorCode::PromptUnreadable);
        assert!(!status.message().contains(&saved.file));
    }

    #[tokio::test]
    async fn an_ask_answers_with_the_chat_it_started_or_named() {
        let directory = tempfile::tempdir().expect("test directory");
        let (runtime, _events) =
            runtime_with(directory.path(), logging_assistants(&Arc::default()));
        let harness = harness(runtime, DaemonLifetime::Persistent);
        let workdir = directory.path().to_string_lossy().into_owned();
        let ask = |chat: wire::ask_request::Chat| {
            let request = wire::AskRequest {
                text: "hi".to_owned(),
                assistant_id: wire::AssistantId::Codex.into(),
                chat: Some(chat),
                ..Default::default()
            };
            let asked = harness.rpc.ask(tonic::Request::new(request));
            async { asked.await.expect("the ask is taken").into_inner().chat }
        };
        let started = || {
            wire::ask_request::Chat::Start(wire::StartChat {
                workdir: workdir.clone(),
                quote: None,
                quoted_entry_id: None,
            })
        };

        let first = ask(started()).await.expect("a started ask names its chat");
        let second = ask(started()).await.expect("a started ask names its chat");
        let named = ask(wire::ask_request::Chat::Named(wire::NamedChat {
            name: first.name.clone(),
            ..Default::default()
        }))
        .await;
        let folder = ask(wire::ask_request::Chat::Folder(wire::FolderChat {
            workdir: workdir.clone(),
            new_session: false,
        }))
        .await;

        assert_eq!(first.assistant_id, wire::AssistantId::Codex as i32);
        assert_eq!(first.name, "hi", "named from its first question");
        assert_eq!(second.name, "hi 2", "a taken name takes a number");
        assert_eq!(named, Some(first));
        assert_eq!(folder, None, "a folder's own chat has no key");
        harness.stop().await;
    }

    #[tokio::test]
    async fn the_chat_service_deletes_a_chat_and_refuses_one_it_cannot_name() {
        let directory = tempfile::tempdir().expect("test directory");
        let (runtime, _events) =
            runtime_with(directory.path(), logging_assistants(&Arc::default()));
        let harness = harness(runtime, DaemonLifetime::OnDemand);
        let delete = |chat| {
            harness
                .rpc
                .delete_chat(tonic::Request::new(wire::DeleteChatRequest { chat }))
        };

        let missing = delete(Some(wire::ChatKey {
            assistant_id: wire::AssistantId::Codex.into(),
            name: "plans".to_owned(),
        }))
        .await;
        let unnamed = delete(None).await.expect_err("names no chat");

        assert!(
            !missing
                .expect("a missing chat deletes")
                .into_inner()
                .deleted
        );
        assert_eq!(code(&unnamed), RpcErrorCode::InvalidRequest);
        harness.stop().await;
    }

    #[tokio::test]
    async fn an_on_demand_daemon_neither_lists_nor_cancels_a_chats_asks() {
        let directory = tempfile::tempdir().expect("test directory");
        let (_runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);
        let chat = || {
            Some(wire::ChatKey {
                assistant_id: wire::AssistantId::Codex.into(),
                name: "plans".to_owned(),
            })
        };

        let listed = rpc
            .list_pending_asks(tonic::Request::new(wire::ListPendingAsksRequest {
                chat: chat(),
            }))
            .await
            .expect_err("an on-demand daemon keeps no asks");
        let cancelled = rpc
            .cancel_chat(tonic::Request::new(wire::CancelChatRequest {
                chat: chat(),
            }))
            .await
            .expect_err("an on-demand daemon keeps no asks");

        assert_eq!(code(&listed), RpcErrorCode::Unsupported);
        assert_eq!(code(&cancelled), RpcErrorCode::Unsupported);
    }

    #[tokio::test]
    async fn a_prompt_reads_its_instructions_or_says_why_it_cannot() {
        use wire::get_prompt_request::Source;
        use wire::get_prompt_response::Contents;

        let directory = tempfile::tempdir().expect("test directory");
        let (_runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);
        let saved = rpc
            .save_prompt(tonic::Request::new(save_request(None, "Three bullets.")))
            .await
            .expect("saves")
            .into_inner();
        let file = |name: &str| directory.path().join(name).to_string_lossy().into_owned();
        std::fs::write(file("blank.md"), "").expect("blank");
        std::fs::write(file("large.md"), "x".repeat(16 * 1024 + 1)).expect("large");
        let get = |source| {
            rpc.get_prompt(tonic::Request::new(wire::GetPromptRequest {
                source: Some(source),
            }))
        };
        let contents = |response: Result<tonic::Response<wire::GetPromptResponse>, _>| {
            response.expect("reads").into_inner().contents
        };
        let refused_code =
            |response: Result<_, tonic::Status>| code(&response.expect_err("refused"));

        assert_eq!(
            contents(get(Source::PromptId(saved.id)).await),
            Some(Contents::Instructions("Three bullets.".to_owned()))
        );
        assert_eq!(
            contents(get(Source::File(file("blank.md"))).await),
            Some(Contents::Instructions(String::new()))
        );
        assert_eq!(
            contents(get(Source::File(file("gone.md"))).await),
            Some(Contents::Missing(true))
        );
        assert_eq!(
            refused_code(get(Source::File(file("large.md"))).await),
            RpcErrorCode::PromptUnreadable
        );
        assert_eq!(
            refused_code(get(Source::PromptId("gone".to_owned())).await),
            RpcErrorCode::PromptMissing
        );
    }

    #[tokio::test]
    async fn a_removed_prompt_leaves_the_list_and_keeps_its_file() {
        let directory = tempfile::tempdir().expect("test directory");
        let (runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);
        let saved = rpc
            .save_prompt(tonic::Request::new(save_request(None, "Three bullets.")))
            .await
            .expect("saves")
            .into_inner();
        let remove = || {
            rpc.remove_prompt(tonic::Request::new(wire::RemovePromptRequest {
                id: saved.id.clone(),
            }))
        };

        let removed = remove().await.expect("removes").into_inner();

        assert_eq!(removed.file, saved.file);
        assert_eq!(
            std::fs::read_to_string(&removed.file).expect("the file stays"),
            "Three bullets."
        );
        let prompts = runtime
            .settings()
            .snapshot()
            .expect("snapshot")
            .settings
            .prompts;
        assert!(prompts.entries().is_empty());
        let refused = remove().await.expect_err("no prompt has that ID now");
        assert_eq!(code(&refused), RpcErrorCode::PromptMissing);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_owed_note_is_listed_written_once_final_and_then_gone() {
        let directory = tempfile::tempdir().expect("test directory");
        let log = Arc::new(Mutex::new(Log::default()));
        let (runtime, _events) = runtime_with(directory.path(), logging_assistants(&log));
        let harness = harness(runtime, DaemonLifetime::Persistent);
        let rpc = &harness.rpc;
        let history = rpc.runtime.history();
        let (session, entry) = ended_call(directory.path(), history, &rpc.notes);
        assert!(rpc.notes.owe(&session, entry, Some("Zoom")));
        let owed = || async {
            let request = tonic::Request::new(wire::ListOwedNotesRequest {});
            let listed = rpc.list_owed_notes(request).await.expect("the notes list");
            listed.into_inner().notes
        };
        let write = || async {
            let request = tonic::Request::new(wire::WriteNoteRequest {
                session_id: session.clone(),
                assistant_id: Some(wire::AssistantId::ClaudeCode.into()),
            });
            rpc.write_note(request).await
        };
        let pending = owed().await;
        assert_eq!(pending[0].call_name, "Zoom");
        assert_eq!(pending[0].session_id, session);
        let early = write().await.expect_err("the transcript isn't final");
        assert_eq!(code(&early), RpcErrorCode::Busy);

        let folder = rpc.notes.folder().expect("the sessions open");
        folder.make_final_for_tests(&session).expect("it is final");
        write().await.expect("the note begins");
        tokio::time::timeout(Duration::from_secs(10), async {
            while rpc.notes.join(&session).is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the note is written");
        assert!(owed().await.is_empty());

        assert_eq!(history.results(entry).expect("results list").len(), 1);
        let gone = write().await.expect_err("nothing is owed now");
        assert_eq!(code(&gone), RpcErrorCode::SessionChanged);
        let cancel = wire::CancelNoteRequest {
            session_id: session.clone(),
        };
        rpc.cancel_note(tonic::Request::new(cancel))
            .await
            .expect("a note nobody owes can be cancelled");
        harness.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_note_ends_its_run_and_is_handed_to_nobody() {
        let directory = tempfile::tempdir().expect("test directory");
        let (begun, has_begun) = std::sync::mpsc::channel();
        let log = Arc::new(Mutex::new(Log {
            waits_for_cancel: true,
            meanwhile: Some(Box::new(move || begun.send(()).unwrap())),
            ..Log::default()
        }));
        let (runtime, events) = runtime_with(directory.path(), logging_assistants(&log));
        let harness = harness(runtime, DaemonLifetime::Persistent);
        let rpc = &harness.rpc;
        let (session, entry) = ended_call(directory.path(), rpc.runtime.history(), &rpc.notes);
        assert!(rpc.notes.owe(&session, entry, Some("Zoom")));
        let folder = rpc.notes.folder().expect("the sessions open");
        folder.make_final_for_tests(&session).expect("it is final");
        let write = |assistant_id: Option<wire::AssistantId>| {
            rpc.write_note(tonic::Request::new(wire::WriteNoteRequest {
                session_id: session.clone(),
                assistant_id: assistant_id.map(Into::into),
            }))
        };
        write(Some(wire::AssistantId::ClaudeCode))
            .await
            .expect("the note begins");
        has_begun
            .recv_timeout(Duration::from_secs(10))
            .expect("the assistant runs");

        // All that is left of a CancelNote whose client went away.
        rpc.notes.cancel(&session).expect("it is cancelled");
        let joined = write(None).await.map(drop).map_err(|status| code(&status));
        let begun = write(Some(wire::AssistantId::ClaudeCode)).await;
        let begun = begun.map(drop).map_err(|status| code(&status));
        let ended =
            std::iter::from_fn(|| events.recv_timeout(Duration::from_secs(2)).ok()).any(|stage| {
                matches!(
                    stage.kind,
                    aria_assistant::chat::ChatStageKind::Failed {
                        code: RpcErrorCode::Cancelled,
                        ..
                    }
                )
            });

        assert_eq!(
            (joined, begun, ended),
            (
                Err(RpcErrorCode::SessionChanged),
                Err(RpcErrorCode::SessionChanged),
                true
            )
        );
        harness.stop().await;
    }

    #[tokio::test]
    async fn an_on_demand_daemon_runs_no_prompt_and_says_how_to_start_one() {
        let directory = tempfile::tempdir().expect("test directory");
        let (_runtime, rpc) = rpc(directory.path(), DaemonLifetime::OnDemand);

        let refused = rpc
            .run_prompt(tonic::Request::new(wire::RunPromptRequest {
                input: Some(wire::run_prompt_request::Input::Text(
                    "we met on Friday".to_owned(),
                )),
                prompt: Some(wire::run_prompt_request::Prompt::PromptId(
                    "summary".to_owned(),
                )),
                ..Default::default()
            }))
            .await
            .expect_err("an on-demand daemon runs no prompt");

        let failure = crate::ipc::protocol::rpc_failure(&refused).expect("a verdict");
        assert_eq!(failure.code, RpcErrorCode::Unsupported);
        assert!(
            failure.message.contains("aria daemon"),
            "{}",
            failure.message
        );
    }

    #[tokio::test]
    async fn model_catalog_lists_independent_groups_and_preserves_discovery_failures() {
        use aria_assistant::chat::{AssistantModel, ModelGroup, ModelSource};
        let directory = tempfile::tempdir().unwrap();
        let (mut runtime, _events) =
            runtime_with(directory.path(), logging_assistants(&Arc::default()));
        let overrides = runtime.assistant_overrides.as_mut().unwrap();
        overrides.ready = Box::new(|id, _| match id {
            AssistantId::ClaudeCode => AssistantStatus::SignedOut { fix: "sign in" },
            _ => AssistantStatus::Ready,
        });
        overrides.models = Box::new(|id, _| match id {
            AssistantId::Codex => Err(AssistantError::Timeout(Duration::from_secs(30))),
            AssistantId::Antigravity => Ok(vec![AssistantModel {
                id: "gemini".into(),
                name: "Gemini".into(),
            }]),
            _ => panic!("unexpected CLI discovery for {id:?}"),
        });
        overrides.local_group = Box::new(|| ModelGroup {
            assistant_id: AssistantId::LocalModel,
            status: AssistantStatus::Ready,
            sources: vec![ModelSource {
                server: Some(aria_settings::LocalProvider::loopback(
                    11434.try_into().unwrap(),
                )),
                models: Ok(["qwen:latest", "llama:latest", "exact", "exact:latest"]
                    .into_iter()
                    .map(|id| AssistantModel {
                        id: id.into(),
                        name: id.into(),
                    })
                    .collect()),
                saved_alias: Some(("qwen".into(), "qwen:latest".into())),
            }],
        });
        let harness = harness(runtime, DaemonLifetime::Persistent);
        let mut stream = harness
            .rpc
            .list_model_catalog(Request::new(wire::ListModelCatalogRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let mut groups = std::collections::HashMap::new();
        while let Some(message) = stream.next().await {
            let group = message.unwrap();
            let id = group.assistant.as_ref().unwrap().id();
            assert!(groups.insert(id, group).is_none());
        }
        assert_eq!(groups.len(), AssistantId::ALL.len());
        let claude = &groups[&wire::AssistantId::ClaudeCode];
        assert!(claude.is_fallback_assistant && claude.sources.is_empty());
        assert_eq!(
            claude.assistant.as_ref().unwrap().status(),
            wire::AssistantStatus::SignedOut
        );
        let failed = &groups[&wire::AssistantId::Codex].sources[0];
        assert_eq!(
            failed.failure,
            Some(wire::ErrorCode::AssistantTimeout as i32)
        );
        let antigravity = &groups[&wire::AssistantId::Antigravity].sources[0];
        assert_eq!(antigravity.models[0].id, "gemini");
        assert!(antigravity.endpoint.is_none());
        let local = &groups[&wire::AssistantId::LocalModel].sources[0];
        assert_eq!(
            local.endpoint.as_deref(),
            Some("http://127.0.0.1:11434/v1/chat/completions")
        );
        assert_eq!(local.models[0].id, "qwen:latest");
        assert_eq!(local.saved_alias.as_ref().unwrap().saved_id, "qwen");
        assert_eq!(local.other_aliases.len(), 1);
        assert_eq!(local.other_aliases["llama"], "llama:latest");
        harness.stop().await;
    }

    #[tokio::test]
    async fn dropping_the_model_catalog_cancels_slow_groups_after_a_fast_result() {
        let directory = tempfile::tempdir().unwrap();
        let (harness, mut started) = discovering(directory.path());
        let mut stream = harness
            .rpc
            .list_model_catalog(Request::new(wire::ListModelCatalogRequest::default()))
            .await
            .unwrap()
            .into_inner();
        let first = stream.next().await.unwrap().unwrap();
        assert_eq!(first.assistant.unwrap().id(), wire::AssistantId::LocalModel);
        let token = started.recv().await.unwrap();
        assert!(!token.is_cancelled());
        drop(stream);
        assert!(token.is_cancelled());
        harness.stop().await;
    }

    #[tokio::test]
    async fn catalog_filters_before_discovery_and_shutdown_cancels_the_stream() {
        let directory = tempfile::tempdir().unwrap();
        let (harness, mut started) = discovering(directory.path());
        let codex = wire::AssistantId::Codex as i32;
        let mut stream = harness
            .rpc
            .list_model_catalog(Request::new(wire::ListModelCatalogRequest {
                supported_ids: vec![codex, 99, codex],
            }))
            .await
            .unwrap()
            .into_inner();
        let token = started.recv().await.unwrap();
        harness.shutdown.cancel();
        assert!(token.is_cancelled());
        let error = stream.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::Cancelled);
        assert!(stream.next().await.is_none());
        harness.stop().await;
    }

    #[tokio::test]
    async fn a_dropped_request_cancels_model_discovery() {
        let directory = tempfile::tempdir().expect("test directory");
        let (
            Harness {
                rpc,
                shutdown,
                actor,
            },
            mut observed,
        ) = discovering(directory.path());
        let request = tokio::spawn(async move {
            rpc.list_models(tonic::Request::new(wire::ListAssistantModelsRequest {
                assistant_id: wire::AssistantId::Codex.into(),
            }))
            .await
        });
        let cancel = tokio::time::timeout(std::time::Duration::from_secs(1), observed.recv())
            .await
            .expect("discovery starts")
            .expect("discovery token");

        request.abort();

        assert!(request.await.expect_err("request aborted").is_cancelled());
        assert!(cancel.is_cancelled());
        shutdown.cancel();
        actor.await.expect("the actor drains");
    }

    #[tokio::test]
    async fn shutdown_cancels_model_discovery() {
        let directory = tempfile::tempdir().expect("test directory");
        let (
            Harness {
                rpc,
                shutdown,
                actor,
            },
            mut observed,
        ) = discovering(directory.path());
        let request = tokio::spawn(async move {
            rpc.list_models(tonic::Request::new(wire::ListAssistantModelsRequest {
                assistant_id: wire::AssistantId::Codex.into(),
            }))
            .await
        });
        let cancel = tokio::time::timeout(std::time::Duration::from_secs(1), observed.recv())
            .await
            .expect("discovery starts")
            .expect("discovery token");

        shutdown.cancel();

        assert!(cancel.is_cancelled());
        assert!(request.await.expect("request finishes").is_err());
        actor.await.expect("the actor drains");
    }

    #[tokio::test]
    async fn an_older_client_gets_only_the_assistants_it_knows_with_their_status_and_fix() {
        let directory = tempfile::tempdir().expect("test directory");
        let log = Arc::new(Mutex::new(Log::default()));
        let (mut runtime, _events) = runtime_with(directory.path(), logging_assistants(&log));
        runtime.assistant_overrides.as_mut().unwrap().ready =
            Box::new(|assistant_id, _cancel| match assistant_id {
                AssistantId::ClaudeCode => AssistantStatus::SignedOut { fix: "sign in" },
                AssistantId::Codex => AssistantStatus::Ready,
                AssistantId::LocalModel => AssistantStatus::ModelMissing {
                    model: "qwen".to_owned(),
                },
                AssistantId::Antigravity => panic!("the client did not request this check"),
            });
        let harness = harness(runtime, DaemonLifetime::Persistent);

        let listed = harness
            .rpc
            .list_assistants(Request::new(wire::ListAssistantsRequest::default()))
            .await
            .expect("the list")
            .into_inner()
            .assistants;

        let statuses: Vec<_> = listed
            .iter()
            .map(|assistant| {
                (
                    assistant.id,
                    assistant.status,
                    assistant.fix.as_str(),
                    assistant.needs_model,
                )
            })
            .collect();
        assert_eq!(
            statuses,
            [
                (
                    wire::AssistantId::ClaudeCode as i32,
                    wire::AssistantStatus::SignedOut as i32,
                    "sign in",
                    false
                ),
                (
                    wire::AssistantId::Codex as i32,
                    wire::AssistantStatus::Ready as i32,
                    "",
                    false
                ),
                (
                    wire::AssistantId::LocalModel as i32,
                    wire::AssistantStatus::ModelMissing as i32,
                    "load qwen into the model server, such as with ollama pull",
                    true
                ),
            ]
        );
        harness.stop().await;
    }

    type Checks = Arc<Mutex<Vec<AssistantId>>>;

    #[tokio::test]
    async fn a_newer_client_checks_only_shared_assistants_once_in_daemon_order() {
        let directory = tempfile::tempdir().expect("test directory");
        let checked = Checks::default();
        let (rpc, ()) = signing(directory.path(), |assistants| {
            checking(assistants, &checked, |_| AssistantStatus::Ready);
        });
        let listed = rpc
            .list_assistants(Request::new(wire::ListAssistantsRequest {
                supported_ids: vec![4, 99, 2, 4],
            }))
            .await
            .expect("unknown IDs are ignored")
            .into_inner()
            .assistants;

        assert_eq!(
            *checked.lock().unwrap(),
            [AssistantId::Codex, AssistantId::Antigravity]
        );
        assert_eq!(listed.iter().map(|row| row.id).collect::<Vec<_>>(), [2, 4]);
        let antigravity = &listed[1];
        assert_eq!(antigravity.name, "Antigravity");
        assert!(!antigravity.needs_model);
        let Some(wire::assistant::Kind::CommandLineApp(app)) = &antigravity.kind else {
            panic!("Antigravity uses the agy CLI");
        };
        assert_eq!(app.sign_in_methods, [wire::SignInMethod::Browser as i32]);
        assert_eq!(app.browser(), wire::AssistantBrowserOpener::App);
        assert_eq!(app.terminal.as_ref().unwrap().command, "agy login");
        assert_eq!(app.status_command, "agy login --status");
    }

    fn checking(
        assistants: &mut AssistantOverrides,
        checked: &Checks,
        status: impl Fn(AssistantId) -> AssistantStatus + Send + Sync + 'static,
    ) {
        let checked = Arc::clone(checked);
        assistants.ready = Box::new(move |assistant_id, _cancel| {
            checked
                .lock()
                .expect("the checks are not poisoned")
                .push(assistant_id);
            status(assistant_id)
        });
    }

    fn codex_signed_out(assistant_id: AssistantId) -> AssistantStatus {
        match assistant_id {
            AssistantId::Codex => AssistantStatus::SignedOut { fix: "sign in" },
            AssistantId::ClaudeCode | AssistantId::LocalModel | AssistantId::Antigravity => {
                AssistantStatus::Ready
            }
        }
    }

    fn ready_once_signed_in(
        signed_in: &Arc<AtomicBool>,
    ) -> impl Fn(AssistantId) -> AssistantStatus + Send + Sync + 'static {
        let signed_in = Arc::clone(signed_in);
        move |assistant_id| {
            if signed_in.load(Ordering::SeqCst) {
                AssistantStatus::Ready
            } else {
                codex_signed_out(assistant_id)
            }
        }
    }

    fn signing<T>(
        directory: &Path,
        script: impl FnOnce(&mut AssistantOverrides) -> T,
    ) -> (ChatRpc, T) {
        let (mut runtime, _events) = runtime_with(directory, logging_assistants(&Arc::default()));
        let scripted = script(
            runtime
                .assistant_overrides
                .as_mut()
                .expect("a test runtime"),
        );
        let runtime = Arc::new(runtime);
        let (handle, _actor) = crate::daemon::chat::channel(Arc::clone(&runtime));
        let tasks = RuntimeTasks::new();
        let rpc = serving(handle, &runtime, DaemonLifetime::OnDemand, &tasks);
        (rpc, scripted)
    }

    struct Parked {
        started: tokio::sync::mpsc::UnboundedReceiver<CancelToken>,
        release: std::sync::mpsc::Sender<()>,
    }

    impl Parked {
        async fn started(&mut self) -> CancelToken {
            tokio::time::timeout(Duration::from_secs(1), self.started.recv())
                .await
                .expect("the sign-in starts")
                .expect("a cancel token")
        }
    }

    fn parking(assistants: &mut AssistantOverrides) -> Parked {
        let (started, starts) = tokio::sync::mpsc::unbounded_channel();
        let (release, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        assistants.sign_in = Box::new(move |_assistant_id, _method, cancel, _progress| {
            started.send(cancel.clone()).expect("the test waits");
            released
                .lock()
                .expect("the release is not poisoned")
                .recv()
                .expect("the test releases the sign-in");
            if cancel.is_cancelled() {
                Err(SignInError::Cancelled)
            } else {
                Ok(())
            }
        });
        Parked {
            started: starts,
            release,
        }
    }

    fn sign_in_request(
        assistant_id: wire::AssistantId,
        method: wire::SignInMethod,
    ) -> Request<wire::SignInAssistantRequest> {
        Request::new(wire::SignInAssistantRequest {
            assistant_id: assistant_id.into(),
            method: method.into(),
        })
    }

    fn check_request(assistant_id: wire::AssistantId) -> Request<wire::CheckAssistantRequest> {
        Request::new(wire::CheckAssistantRequest {
            assistant_id: assistant_id.into(),
            wait_for_sign_in: false,
        })
    }

    fn row(assistant_id: AssistantId, status: AssistantStatus) -> Result<Event, RpcErrorCode> {
        Ok(Event::Assistant(wire::Assistant::from((
            assistant_id,
            status,
        ))))
    }

    fn refusal(
        signed_in: Result<Response<ChatStream<wire::SignInAssistantResponse>>, Status>,
    ) -> RpcErrorCode {
        match signed_in {
            Ok(_) => panic!("the sign-in was admitted"),
            Err(status) => code(&status),
        }
    }

    async fn drained(
        signed_in: Result<Response<ChatStream<wire::SignInAssistantResponse>>, Status>,
    ) -> Vec<Result<Event, RpcErrorCode>> {
        signed_in
            .expect("the sign-in is admitted")
            .into_inner()
            .map(|sent| match sent {
                Ok(response) => Ok(response.event.expect("an event")),
                Err(status) => Err(code(&status)),
            })
            .collect()
            .await
    }

    #[tokio::test]
    async fn a_request_naming_nothing_to_check_or_sign_in_is_refused_before_any_check() {
        let directory = tempfile::tempdir().expect("test directory");
        let checked = Checks::default();
        let signed_in = Arc::new(AtomicUsize::new(0));
        let (rpc, ()) = signing(directory.path(), |assistants| {
            checking(assistants, &checked, codex_signed_out);
            let signed_in = Arc::clone(&signed_in);
            assistants.sign_in = Box::new(move |_assistant_id, _method, _cancel, _progress| {
                signed_in.fetch_add(1, Ordering::SeqCst);
                Ok(())
            });
        });
        let codex = wire::AssistantId::Codex as i32;
        let browser = wire::SignInMethod::Browser as i32;

        let refused = rpc
            .check_assistant(Request::new(wire::CheckAssistantRequest {
                assistant_id: 0,
                wait_for_sign_in: false,
            }))
            .await
            .expect_err("names no assistant");
        assert_eq!(code(&refused), RpcErrorCode::InvalidRequest);
        for (assistant_id, method) in [
            (0, browser),
            (codex, 0),
            (wire::AssistantId::LocalModel as i32, browser),
            (
                wire::AssistantId::ClaudeCode as i32,
                wire::SignInMethod::DeviceCode as i32,
            ),
            (
                wire::AssistantId::Antigravity as i32,
                wire::SignInMethod::DeviceCode as i32,
            ),
        ] {
            let refused = rpc
                .sign_in(Request::new(wire::SignInAssistantRequest {
                    assistant_id,
                    method,
                }))
                .await;
            assert_eq!(
                refusal(refused),
                RpcErrorCode::InvalidRequest,
                "{assistant_id} by {method}"
            );
        }
        assert!(checked.lock().unwrap().is_empty());
        assert_eq!(signed_in.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_sign_in_starts_only_from_a_fresh_sign_out() {
        let cases: [(fn() -> AssistantStatus, _); 2] = [
            (|| AssistantStatus::Ready, Some(AssistantStatus::Ready)),
            (
                || AssistantStatus::NotInstalled {
                    binary: "codex".into(),
                },
                None,
            ),
        ];
        for (status, answered) in cases {
            let directory = tempfile::tempdir().expect("test directory");
            let checked = Checks::default();
            let signed_in = Arc::new(AtomicUsize::new(0));
            let (rpc, ()) = signing(directory.path(), |assistants| {
                checking(assistants, &checked, move |_| status());
                let signed_in = Arc::clone(&signed_in);
                assistants.sign_in = Box::new(move |_assistant_id, _method, _cancel, _progress| {
                    signed_in.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                });
            });

            let sent = drained(
                rpc.sign_in(sign_in_request(
                    wire::AssistantId::Codex,
                    wire::SignInMethod::Browser,
                ))
                .await,
            )
            .await;

            let expected = match answered {
                Some(status) => row(AssistantId::Codex, status),
                None => Err(RpcErrorCode::AssistantUnavailable),
            };
            assert_eq!(sent, [expected]);
            assert_eq!(*checked.lock().unwrap(), [AssistantId::Codex]);
            assert_eq!(signed_in.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn a_sign_in_sends_what_the_cli_offers_then_the_assistant_checked_after() {
        let device_code = SignInProgress::DeviceCode {
            verification_url: "https://auth.openai.com/codex/device".to_owned(),
            user_code: "ABCD-1234".to_owned(),
        };
        let link = CODEX_LINK.to_owned();
        for (method, offered, event) in [
            (
                wire::SignInMethod::Browser,
                SignInProgress::Link(link.clone()),
                Event::Link(link.clone()),
            ),
            (
                wire::SignInMethod::DeviceCode,
                device_code,
                Event::DeviceCode(wire::SignInDeviceCode {
                    verification_url: "https://auth.openai.com/codex/device".to_owned(),
                    user_code: "ABCD-1234".to_owned(),
                }),
            ),
        ] {
            let directory = tempfile::tempdir().expect("test directory");
            let checked = Checks::default();
            let signed_in = Arc::new(AtomicBool::new(false));
            let (rpc, ()) = signing(directory.path(), |assistants| {
                checking(assistants, &checked, ready_once_signed_in(&signed_in));
                let signed_in = Arc::clone(&signed_in);
                assistants.sign_in = Box::new(move |_assistant_id, _method, _cancel, progress| {
                    progress(offered.clone());
                    signed_in.store(true, Ordering::SeqCst);
                    Ok(())
                });
            });

            let sent = drained(
                rpc.sign_in(sign_in_request(wire::AssistantId::Codex, method))
                    .await,
            )
            .await;

            assert_eq!(
                sent,
                [Ok(event), row(AssistantId::Codex, AssistantStatus::Ready)]
            );
            assert_eq!(
                *checked.lock().unwrap(),
                [AssistantId::Codex, AssistantId::Codex],
                "checked before and after"
            );
        }
    }

    #[tokio::test]
    async fn a_running_sign_in_turns_away_a_second_and_a_check_of_its_assistant() {
        let directory = tempfile::tempdir().expect("test directory");
        let (rpc, mut parked) = signing(directory.path(), |assistants| {
            checking(assistants, &Checks::default(), codex_signed_out);
            parking(assistants)
        });
        let running = rpc
            .sign_in(sign_in_request(
                wire::AssistantId::Codex,
                wire::SignInMethod::Browser,
            ))
            .await;
        let cancel = parked.started().await;

        let second = rpc
            .sign_in(sign_in_request(
                wire::AssistantId::ClaudeCode,
                wire::SignInMethod::Browser,
            ))
            .await;
        let signing_in = rpc
            .check_assistant(check_request(wire::AssistantId::Codex))
            .await
            .expect_err("Codex is signing in");
        let other = rpc
            .check_assistant(check_request(wire::AssistantId::ClaudeCode))
            .await
            .expect("another assistant checks")
            .into_inner();

        assert_eq!(refusal(second), RpcErrorCode::Busy);
        assert_eq!(code(&signing_in), RpcErrorCode::Busy);
        assert_eq!(
            other.assistant,
            Some(wire::Assistant::from((
                AssistantId::ClaudeCode,
                AssistantStatus::Ready
            )))
        );
        assert!(!cancel.is_cancelled(), "a refusal leaves the first running");
        parked.release.send(()).expect("the sign-in waits");
        assert_eq!(
            drained(running).await,
            [row(
                AssistantId::Codex,
                AssistantStatus::SignedOut { fix: "sign in" }
            )]
        );
    }

    #[tokio::test]
    async fn hanging_up_cancels_the_sign_in_and_frees_the_daemon_once_its_cli_stops() {
        let directory = tempfile::tempdir().expect("test directory");
        let (rpc, mut parked) = signing(directory.path(), |assistants| {
            checking(assistants, &Checks::default(), codex_signed_out);
            parking(assistants)
        });
        let next = || {
            rpc.sign_in(sign_in_request(
                wire::AssistantId::ClaudeCode,
                wire::SignInMethod::Browser,
            ))
        };
        let running = rpc
            .sign_in(sign_in_request(
                wire::AssistantId::Codex,
                wire::SignInMethod::Browser,
            ))
            .await
            .expect("the sign-in is admitted");
        let cancel = parked.started().await;

        drop(running);

        assert!(cancel.is_cancelled());
        assert_eq!(
            refusal(next().await),
            RpcErrorCode::Busy,
            "the CLI has not stopped yet"
        );
        parked.release.send(()).expect("the sign-in waits");
        let deadline = Instant::now() + Duration::from_secs(2);
        let admitted = loop {
            match next().await {
                Ok(admitted) => break admitted,
                Err(status) if code(&status) == RpcErrorCode::Busy && Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(status) => panic!("the next sign-in is refused: {status}"),
            }
        };
        assert_eq!(
            drained(Ok(admitted)).await,
            [row(AssistantId::ClaudeCode, AssistantStatus::Ready)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cleanup_check_waits_but_never_cancels_another_clients_login() {
        let directory = tempfile::tempdir().expect("test directory");
        let (rpc, ()) = signing(directory.path(), |assistants| {
            assistants.ready = Box::new(|_, _| panic!("must not probe during login"));
        });
        let cancellation = CancellationToken::new();
        let _permit = rpc
            .sign_ins
            .admit(AssistantId::Codex, &cancellation)
            .unwrap();
        let mut request = check_request(wire::AssistantId::Codex);
        request.get_mut().wait_for_sign_in = true;
        let start = tokio::time::Instant::now();
        let busy = rpc.check_assistant(request).await.unwrap_err();
        assert_eq!(code(&busy), RpcErrorCode::Busy);
        assert_eq!(start.elapsed(), STOPPING_SIGN_IN_WAIT);
        assert!(!cancellation.is_cancelled());
    }

    #[test]
    fn a_cleanup_check_on_another_connection_can_arrive_before_the_hang_up() {
        let mut assistants = AssistantOverrides::faking(logging_assistants(&Arc::default()));
        let stopped = Arc::new(AtomicBool::new(false));
        assistants.ready = Box::new({
            let stopped = Arc::clone(&stopped);
            move |id, _| {
                if stopped.load(Ordering::Acquire) {
                    AssistantStatus::Ready
                } else {
                    codex_signed_out(id)
                }
            }
        });
        let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
        assistants.sign_in = Box::new(move |_, _, cancel, _| {
            started.send(()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.is_cancelled() && Instant::now() < deadline {
                std::thread::park_timeout(Duration::from_millis(5));
            }
            assert!(cancel.is_cancelled());
            stopped.store(true, Ordering::Release);
            Err(SignInError::Cancelled)
        });
        let daemon = HostedDaemon::chatting(assistants);
        client_runtime().block_on(async {
            use wire::chat_service_client::ChatServiceClient;

            let mut login = ChatServiceClient::new(daemon.channel().await);
            let mut checks = ChatServiceClient::new(daemon.channel().await);
            let mut ordinary = checks.clone();
            let codex = wire::AssistantId::Codex;
            let stream = login
                .sign_in(sign_in_request(codex, wire::SignInMethod::Browser))
                .await
                .expect("sign-in admitted");
            starts.recv().await.expect("the worker started");
            let mut request = check_request(codex);
            request.get_mut().wait_for_sign_in = true;
            let check = checks.check_assistant(request);
            tokio::pin!(check);
            tokio::select! {
                biased;
                result = &mut check => panic!("checked during login: {result:?}"),
                result = ordinary.check_assistant(check_request(codex)) => {
                    assert_eq!(code(&result.unwrap_err()), RpcErrorCode::Busy);
                }
            }
            drop(stream);
            drop(login);
            let row = check.await.unwrap().into_inner().assistant.unwrap();
            assert_eq!(row.status(), wire::AssistantStatus::Ready);
        });
        daemon.stop();
    }

    #[tokio::test]
    async fn a_check_right_after_a_hang_up_answers_once_the_cli_stops() {
        let directory = tempfile::tempdir().expect("test directory");
        let stopped = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (rpc, mut started) = signing(directory.path(), |assistants| {
            assistants.ready = Box::new({
                let (stopped, seen) = (Arc::clone(&stopped), Arc::clone(&seen));
                move |assistant_id, _cancel| {
                    seen.lock()
                        .expect("the checks are not poisoned")
                        .push(stopped.load(Ordering::SeqCst));
                    codex_signed_out(assistant_id)
                }
            });
            let (starts, started) = tokio::sync::mpsc::unbounded_channel();
            assistants.sign_in = Box::new(move |_assistant_id, _method, cancel, _progress| {
                starts.send(()).expect("the test waits");
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                std::thread::sleep(Duration::from_millis(300));
                stopped.store(true, Ordering::SeqCst);
                Err(SignInError::Cancelled)
            });
            started
        });
        let running = rpc
            .sign_in(sign_in_request(
                wire::AssistantId::Codex,
                wire::SignInMethod::Browser,
            ))
            .await
            .expect("the sign-in is admitted");
        tokio::time::timeout(Duration::from_secs(1), started.recv())
            .await
            .expect("the sign-in starts");

        let live = rpc
            .check_assistant(check_request(wire::AssistantId::Codex))
            .await
            .expect_err("Codex is signing in");
        drop(running);
        let after = rpc
            .check_assistant(check_request(wire::AssistantId::Codex))
            .await
            .expect("the check waits for the cancelled sign-in")
            .into_inner();

        assert_eq!(code(&live), RpcErrorCode::Busy);
        assert_eq!(
            after.assistant,
            Some(wire::Assistant::from((
                AssistantId::Codex,
                AssistantStatus::SignedOut { fix: "sign in" }
            )))
        );
        assert_eq!(
            *seen.lock().unwrap(),
            [false, true],
            "checked before the sign-in, then once its CLI stopped"
        );
    }

    #[tokio::test]
    async fn each_way_a_sign_in_fails_answers_with_its_code() {
        let directory = tempfile::tempdir().expect("test directory");
        let failures = [
            (
                SignInError::Missing {
                    binary: "codex".into(),
                },
                RpcErrorCode::AssistantUnavailable,
            ),
            (SignInError::Unsupported, RpcErrorCode::Unsupported),
            (SignInError::Failed, RpcErrorCode::AssistantFailed),
            (
                SignInError::Timeout(Duration::from_secs(600)),
                RpcErrorCode::AssistantTimeout,
            ),
            (SignInError::Cancelled, RpcErrorCode::Cancelled),
            (SignInError::Cleanup, RpcErrorCode::Internal),
        ];
        let (errors, codes): (Vec<_>, Vec<_>) = failures.into_iter().rev().unzip();
        let (rpc, ()) = signing(directory.path(), |assistants| {
            checking(assistants, &Checks::default(), codex_signed_out);
            let errors = Mutex::new(errors);
            assistants.sign_in = Box::new(move |_assistant_id, _method, _cancel, _progress| {
                Err(errors
                    .lock()
                    .expect("the errors are not poisoned")
                    .pop()
                    .expect("one error per sign-in"))
            });
        });

        for code in codes.into_iter().rev() {
            let sent = drained(
                rpc.sign_in(sign_in_request(
                    wire::AssistantId::Codex,
                    wire::SignInMethod::Browser,
                ))
                .await,
            )
            .await;
            assert_eq!(sent, [Err(code)]);
        }
    }

    #[test]
    fn an_on_demand_daemon_stays_up_through_a_sign_in_and_idles_out_after() {
        let (started, starts) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let signed_in = Arc::new(AtomicBool::new(false));
        let mut assistants = AssistantOverrides::faking(logging_assistants(&Arc::default()));
        let ready = ready_once_signed_in(&signed_in);
        assistants.ready = Box::new(move |assistant_id, _cancel| ready(assistant_id));
        assistants.sign_in = Box::new(move |_assistant_id, _method, cancel, _progress| {
            started.send(()).expect("the test waits");
            let released = released.lock().expect("the release is not poisoned");
            while !cancel.is_cancelled() {
                if released.recv_timeout(Duration::from_millis(10)).is_ok() {
                    signed_in.store(true, Ordering::SeqCst);
                    return Ok(());
                }
            }
            Err(SignInError::Cancelled)
        });
        let daemon = HostedDaemon::chatting(assistants);
        let client = client_runtime();

        let sent = client.block_on(async {
            let mut chat =
                wire::chat_service_client::ChatServiceClient::new(daemon.channel().await);
            let mut stream = chat
                .sign_in(wire::SignInAssistantRequest {
                    assistant_id: wire::AssistantId::Codex.into(),
                    method: wire::SignInMethod::Browser.into(),
                })
                .await
                .expect("the sign-in is admitted")
                .into_inner();
            starts
                .recv_timeout(Duration::from_secs(5))
                .expect("the sign-in starts");
            tokio::time::sleep(STARTUP_TIMEOUT + Duration::from_secs(1)).await;
            release.send(()).expect("the sign-in waits");
            let mut sent = Vec::new();
            while let Some(response) = stream.message().await.expect("the sign-in ends cleanly") {
                sent.push(response.event);
            }
            sent
        });
        drop(client);

        assert_eq!(
            sent,
            [Some(Event::Assistant(wire::Assistant::from((
                AssistantId::Codex,
                AssistantStatus::Ready
            ))))]
        );
        let (joined, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            daemon.join();
            joined.send(())
        });
        exited
            .recv_timeout(Duration::from_secs(5))
            .expect("the idle daemon exits on its own");
    }

    #[test]
    fn a_panicking_sign_in_fails_internal_and_frees_the_daemon() {
        let mut assistants = AssistantOverrides::faking(logging_assistants(&Arc::default()));
        assistants.ready = Box::new(|assistant_id, _cancel| codex_signed_out(assistant_id));
        assistants.sign_in = Box::new(|_assistant_id, _method, _cancel, _progress| {
            panic!("the sign-in's worker panics")
        });
        let daemon = HostedDaemon::chatting(assistants);
        let client = client_runtime();

        let (failed, next) = client.block_on(async {
            let mut chat =
                wire::chat_service_client::ChatServiceClient::new(daemon.channel().await);
            let sign_in = |assistant_id: wire::AssistantId| wire::SignInAssistantRequest {
                assistant_id: assistant_id.into(),
                method: wire::SignInMethod::Browser.into(),
            };
            let failed = chat
                .sign_in(sign_in(wire::AssistantId::Codex))
                .await
                .expect("the sign-in is admitted")
                .into_inner()
                .message()
                .await
                .expect_err("the worker panicked");
            let next = chat
                .sign_in(sign_in(wire::AssistantId::ClaudeCode))
                .await
                .expect("the next sign-in is admitted")
                .into_inner()
                .message()
                .await
                .expect("the next sign-in ends cleanly")
                .and_then(|response| response.event);
            (failed, next)
        });
        drop(client);

        assert_eq!(code(&failed), RpcErrorCode::Internal);
        assert_eq!(
            next,
            Some(Event::Assistant(wire::Assistant::from((
                AssistantId::ClaudeCode,
                AssistantStatus::Ready
            ))))
        );
        let (joined, exited) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            daemon.join();
            joined.send(())
        });
        exited
            .recv_timeout(Duration::from_secs(5))
            .expect("nothing the panic left holds the daemon up");
    }

    #[tokio::test]
    async fn shutdown_keeps_the_socket_until_a_disconnected_sign_in_stops() {
        use aria_primitives::local_socket::{ExclusiveListener, LocalSocketError};

        let directory = tempfile::tempdir().expect("test directory");
        let path = directory.path().join("socket");
        let lock = directory.path().join("lock");
        let bind = || ExclusiveListener::bind(&path, &lock);
        let socket = bind().expect("the daemon owns the socket");
        let tasks = RuntimeTasks::new();
        let (mut runtime, _events) =
            runtime_with(directory.path(), logging_assistants(&Arc::default()));
        let assistants = runtime
            .assistant_overrides
            .as_mut()
            .expect("a test runtime");
        checking(assistants, &Checks::default(), codex_signed_out);
        let mut parked = parking(assistants);
        let runtime = Arc::new(runtime);
        let (handle, _actor) = crate::daemon::chat::channel(Arc::clone(&runtime));
        let rpc = serving(handle, &runtime, DaemonLifetime::OnDemand, &tasks);
        let running = rpc
            .sign_in(sign_in_request(
                wire::AssistantId::Codex,
                wire::SignInMethod::Browser,
            ))
            .await
            .expect("the sign-in is admitted");
        let cancel = parked.started().await;
        drop(running);
        assert!(cancel.is_cancelled());

        let shutdown = async move {
            tasks.request_stop();
            tasks.wait().await;
            drop(socket);
        };
        tokio::pin!(shutdown);
        tokio::select! {
            biased;
            () = &mut shutdown => panic!("shutdown skipped the sign-in's cleanup"),
            () = std::future::ready(()) => {}
        }
        assert!(matches!(bind(), Err(LocalSocketError::AlreadyOwned)));

        parked.release.send(()).expect("the sign-in waits");
        tokio::time::timeout(Duration::from_secs(1), shutdown)
            .await
            .expect("shutdown finishes after cleanup");
        bind().expect("a replacement can now own the socket");
    }

    const CODEX_LINK: &str = "https://auth.openai.com/oauth/authorize?state=s&redirect_uri=http://127.0.0.1:1455/auth/callback";

    #[test]
    fn a_session_checks_and_signs_in_through_the_calls_settings_makes() {
        let mut assistants = AssistantOverrides::faking(logging_assistants(&Arc::default()));
        let signed_in = Arc::new(AtomicBool::new(false));
        let ready = ready_once_signed_in(&signed_in);
        assistants.ready = Box::new(move |assistant_id, _cancel| ready(assistant_id));
        assistants.sign_in = Box::new(move |_assistant_id, _method, _cancel, progress| {
            progress(SignInProgress::Link(CODEX_LINK.to_owned()));
            signed_in.store(true, Ordering::SeqCst);
            Ok(())
        });
        let daemon = HostedDaemon::chatting(assistants);
        let session = daemon.session();
        let mut offered = Vec::new();

        let listed = session.list_assistants();
        let before = session.check_assistant(AssistantId::Codex);
        let after = session.sign_in(AssistantId::Codex, SignInMethod::Browser, |progress| {
            offered.push(progress);
        });

        drop(session);
        daemon.stop();
        let listed: Vec<_> = listed
            .expect("the list answers")
            .into_iter()
            .map(|assistant| (assistant.assistant_id, assistant.status))
            .collect();
        assert_eq!(
            listed,
            [
                (AssistantId::ClaudeCode, AssistantReadiness::Ready),
                (AssistantId::Codex, AssistantReadiness::SignedOut),
                (AssistantId::LocalModel, AssistantReadiness::Ready),
                (AssistantId::Antigravity, AssistantReadiness::Ready),
            ]
        );
        let before = before.expect("the check answers");
        assert_eq!(
            (before.status, before.fix.as_deref()),
            (AssistantReadiness::SignedOut, Some("sign in"))
        );
        assert_eq!(offered, [SignInProgress::Link(CODEX_LINK.to_owned())]);
        assert_eq!(
            after.expect("the sign-in ends").status,
            AssistantReadiness::Ready
        );
    }

    #[test]
    fn the_daemon_ends_a_sign_in_whose_offer_fails_its_checks() {
        let mut assistants = AssistantOverrides::faking(logging_assistants(&Arc::default()));
        assistants.ready = Box::new(|assistant_id, _cancel| codex_signed_out(assistant_id));
        let (cancelled, observed) = std::sync::mpsc::channel();
        assistants.sign_in = Box::new(move |_assistant_id, _method, cancel, progress| {
            progress(SignInProgress::Link(
                "https://evil.example/oauth/authorize?state=s".to_owned(),
            ));
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            cancelled
                .send(cancel.is_cancelled())
                .expect("the test waits");
            Err(SignInError::Cancelled)
        });
        let daemon = HostedDaemon::chatting(assistants);
        let session = daemon.session();
        let mut offered = Vec::new();

        let refused = session.sign_in(AssistantId::Codex, SignInMethod::Browser, |progress| {
            offered.push(progress);
        });

        let stopped = observed
            .recv_timeout(Duration::from_secs(10))
            .expect("the sign-in ends");
        drop(session);
        daemon.stop();
        assert!(
            matches!(
                &refused,
                Err(crate::ipc::ClientError::Rpc(failure))
                    if failure.code == RpcErrorCode::AssistantFailed
            ),
            "{refused:?}"
        );
        assert!(offered.is_empty());
        assert!(stopped, "the daemon stopped the assistant's sign-in");
    }
}
