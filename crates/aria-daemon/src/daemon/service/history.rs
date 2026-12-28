use std::sync::Arc;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status};
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use crate::ipc::protocol::{self, OpenedEntry};
use crate::ipc::{HISTORY_HEALTH_SERVICE, wire};
use aria_voice::history::{
    ChatPage, ChatQuery, ClearHistoryResult, HistoryContent, HistoryEntry, HistoryError,
    HistoryPage, HistoryQuery, HistorySection, PromptResult, RetryOptions, Title,
};

use super::super::dictation::DictationRuntime;
use super::super::history::{HistoryHealth, HistoryStore};
use super::super::operation::{Pending, Reply, call, cancellable_call, operation_cancellation};
use super::super::server::ActivityGuard;
use super::super::system_transcription::Sessions;
use super::super::tasks::Supervised;

const MAX_JOBS: usize = 8;

pub(in crate::daemon) struct HistoryRpc {
    commands: mpsc::Sender<Command>,
}

pub(in crate::daemon) struct HistoryWorker {
    commands: mpsc::Receiver<Command>,
    store: Arc<HistoryStore>,
    sessions: Arc<Sessions>,
    runtime: Arc<DictationRuntime>,
    health: HealthReporter,
    health_rx: watch::Receiver<HistoryHealth>,
}

enum Command {
    List(
        HistoryQuery,
        Reply<HistoryPage, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    /// Includes the session ID when its transcript can be edited.
    Get(
        u64,
        Reply<OpenedEntry, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    Rename(
        u64,
        Option<Title>,
        Reply<HistoryEntry, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    Delete(u64, Reply<(), HistoryError>, Option<Arc<ActivityGuard>>),
    Results(
        u64,
        Reply<Vec<PromptResult>, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    Clear(
        Option<HistorySection>,
        Reply<ClearHistoryResult, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    Chat(
        ChatQuery,
        Reply<ChatPage, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
    Retry(
        u64,
        RetryOptions,
        CancelToken,
        Reply<HistoryEntry, HistoryError>,
        Option<Arc<ActivityGuard>>,
    ),
}

impl HistoryRpc {
    pub(in crate::daemon) fn new(
        store: Arc<HistoryStore>,
        sessions: Arc<Sessions>,
        runtime: Arc<DictationRuntime>,
        health: HealthReporter,
    ) -> (Self, HistoryWorker) {
        let (commands, receiver) = mpsc::channel(MAX_JOBS);
        let health_rx = store.subscribe_health();
        (
            Self { commands },
            HistoryWorker {
                commands: receiver,
                store,
                sessions,
                runtime,
                health,
                health_rx,
            },
        )
    }

    async fn submit<T>(
        &self,
        method: &'static str,
        command: Command,
        pending: Pending<T, HistoryError>,
    ) -> Result<T, Status> {
        self.commands
            .try_send(command)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => super::failed(method, &HistoryError::Busy),
                mpsc::error::TrySendError::Closed(_) => {
                    super::failed(method, &HistoryError::Unavailable)
                }
            })?;
        let served = pending
            .wait()
            .await
            .map_err(|error| super::failed(method, &error))?;
        super::served(method);
        Ok(served)
    }
}

impl HistoryWorker {
    pub(in crate::daemon) async fn announce(&self) {
        let health = *self.health_rx.borrow();
        self.publish_health(health).await;
    }

    async fn publish_health(&self, health: HistoryHealth) {
        let status = match health {
            HistoryHealth::Healthy => ServingStatus::Serving,
            HistoryHealth::Unavailable => ServingStatus::NotServing,
        };
        self.health
            .set_service_status(HISTORY_HEALTH_SERVICE, status)
            .await;
    }
}

impl Supervised for HistoryWorker {
    async fn run(mut self, shutdown: CancellationToken) {
        let mut jobs = JoinSet::new();
        let mut maintenance = tokio::time::interval(Duration::from_secs(60));
        maintenance.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = shutdown.cancelled() => break,
                Ok(()) = self.health_rx.changed() => {
                    let health = *self.health_rx.borrow_and_update();
                    self.publish_health(health).await;
                }
                Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                    if result.is_err() {
                        tracing::error!("history maintenance task failed");
                    }
                },
                command = self.commands.recv(), if jobs.len() < MAX_JOBS => {
                    let Some(command) = command else { break; };
                    let store = Arc::clone(&self.store);
                    let sessions = Arc::clone(&self.sessions);
                    match command {
                        Command::List(query, reply, activity) => reply.answer_with(&mut jobs, "history list", move || {
                            let _activity = activity;
                            let said = sessions.transcripts_saying(&query.query);
                            store.list_said(&query, &said)
                        }),
                        Command::Get(id, reply, activity) => reply.answer_with(&mut jobs, "history get", move || {
                            let _activity = activity;
                            let entry = store.get(id)?;
                            let (session_id, chat) = match &entry.content {
                                HistoryContent::SystemTranscription { transcript, .. } => {
                                    (sessions.editable_at(transcript), store.chat_about(id)?)
                                }
                                _ => (None, None),
                            };
                            Ok(OpenedEntry { entry, session_id, chat })
                        }),
                        Command::Rename(id, title, reply, activity) => reply.answer_with(&mut jobs, "history rename", move || {
                            let _activity = activity;
                            sessions.rename_entry(id, title.as_ref())
                        }),
                        Command::Delete(id, reply, activity) => reply.answer_with(&mut jobs, "history delete", move || {
                            let _activity = activity;
                            sessions.delete_entry(id)
                        }),
                        Command::Results(id, reply, activity) => reply.answer_with(&mut jobs, "history results", move || {
                            let _activity = activity;
                            store.results(id)
                        }),
                        Command::Clear(section, reply, activity) => reply.answer_with(&mut jobs, "history clear", move || {
                            let _activity = activity;
                            sessions.clear(section)
                        }),
                        Command::Chat(query, reply, activity) => reply.answer_with(&mut jobs, "history chat", move || {
                            let _activity = activity;
                            store.chat(&query)
                        }),
                        Command::Retry(id, options, cancel, reply, activity) => {
                            let runtime = Arc::clone(&self.runtime);
                            let cancel = operation_cancellation(cancel, shutdown.clone());
                            reply.answer_with(&mut jobs, "history retry", move || {
                                let _activity = activity;
                                runtime.retry_history(id, options, cancel)
                            });
                        }
                    }
                }
                _ = maintenance.tick(), if jobs.is_empty() => {
                    let sessions = Arc::clone(&self.sessions);
                    jobs.spawn_blocking(move || {
                        if let Err(error) = sessions.maintenance() {
                            tracing::warn!(%error, "history maintenance failed");
                        }
                    });
                }
            }
        }
        self.commands.close();
        while let Some(command) = self.commands.recv().await {
            match command {
                Command::List(_, reply, _) => reply.unavailable(),
                Command::Get(_, reply, _) => reply.unavailable(),
                Command::Rename(_, _, reply, _) | Command::Retry(_, _, _, reply, _) => {
                    reply.unavailable();
                }
                Command::Delete(_, reply, _) => {
                    reply.unavailable();
                }
                Command::Results(_, reply, _) => reply.unavailable(),
                Command::Clear(_, reply, _) => reply.unavailable(),
                Command::Chat(_, reply, _) => reply.unavailable(),
            }
        }
        while let Some(result) = jobs.join_next().await {
            if result.is_err() {
                tracing::error!("history maintenance task failed during shutdown");
            }
        }
    }
}

#[tonic::async_trait]
impl wire::history_service_server::HistoryService for HistoryRpc {
    async fn list(
        &self,
        mut request: Request<wire::ListHistoryRequest>,
    ) -> Result<Response<wire::ListHistoryResponse>, Status> {
        const METHOD: &str = "HistoryService/List";
        let activity = ActivityGuard::take(&mut request);
        let query = HistoryQuery::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::List(query, reply, activity));
        self.submit(METHOD, command, pending)
            .await
            .map(|page| Response::new(page.into()))
    }

    async fn get(
        &self,
        mut request: Request<wire::GetHistoryRequest>,
    ) -> Result<Response<wire::HistoryEntry>, Status> {
        const METHOD: &str = "HistoryService/Get";
        let activity = ActivityGuard::take(&mut request);
        let id = protocol::history_id(request.into_inner().id)
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Get(id, reply, activity));
        self.submit(METHOD, command, pending)
            .await
            .map(|opened| Response::new(opened.into()))
    }

    async fn delete(
        &self,
        mut request: Request<wire::DeleteHistoryRequest>,
    ) -> Result<Response<wire::DeleteHistoryResponse>, Status> {
        const METHOD: &str = "HistoryService/Delete";
        let activity = ActivityGuard::take(&mut request);
        let id = protocol::history_id(request.into_inner().id)
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Delete(id, reply, activity));
        self.submit(METHOD, command, pending).await?;
        Ok(Response::new(wire::DeleteHistoryResponse {}))
    }

    async fn get_thread(
        &self,
        mut request: Request<wire::GetThreadRequest>,
    ) -> Result<Response<wire::HistoryThread>, Status> {
        const METHOD: &str = "HistoryService/GetThread";
        let activity = ActivityGuard::take(&mut request);
        let id = protocol::history_id(request.into_inner().entry_id)
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Results(id, reply, activity));
        let results = self.submit(METHOD, command, pending).await?;
        Ok(Response::new(results.into()))
    }

    async fn clear(
        &self,
        mut request: Request<wire::ClearHistoryRequest>,
    ) -> Result<Response<wire::ClearHistoryResponse>, Status> {
        const METHOD: &str = "HistoryService/Clear";
        let activity = ActivityGuard::take(&mut request);
        let section = request
            .into_inner()
            .section
            .map(protocol::history_section)
            .transpose()
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Clear(section, reply, activity));
        let result = self.submit(METHOD, command, pending).await?;
        Ok(Response::new(result.into()))
    }

    async fn rename(
        &self,
        mut request: Request<wire::RenameHistoryRequest>,
    ) -> Result<Response<wire::RenameHistoryResponse>, Status> {
        const METHOD: &str = "HistoryService/Rename";
        let activity = ActivityGuard::take(&mut request);
        let (id, title) = <(u64, Option<Title>)>::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Rename(id, title, reply, activity));
        self.submit(METHOD, command, pending)
            .await
            .map(|entry| Response::new(entry.into()))
    }

    async fn get_chat(
        &self,
        mut request: Request<wire::GetChatRequest>,
    ) -> Result<Response<wire::GetChatResponse>, Status> {
        const METHOD: &str = "HistoryService/GetChat";
        let activity = ActivityGuard::take(&mut request);
        let query = ChatQuery::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) = call(|reply| Command::Chat(query, reply, activity));
        self.submit(METHOD, command, pending)
            .await
            .map(|page| Response::new(page.into()))
    }

    async fn regenerate(
        &self,
        mut request: Request<wire::RegenerateHistoryRequest>,
    ) -> Result<Response<wire::HistoryEntry>, Status> {
        const METHOD: &str = "HistoryService/Regenerate";
        let activity = ActivityGuard::take(&mut request);
        let (id, options) = <(u64, RetryOptions)>::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let (command, pending) =
            cancellable_call(|cancel, reply| Command::Retry(id, options, cancel, reply, activity));
        self.submit(METHOD, command, pending)
            .await
            .map(|entry| Response::new(entry.into()))
    }
}

#[cfg(test)]
mod tests {
    use crate::daemon::testing::{HostedDaemon, client_runtime};
    use crate::ipc::wire;

    #[test]
    fn an_empty_history_lists_and_clears_without_loading_a_model() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let client = client_runtime();

        client.block_on(async {
            let mut history =
                wire::history_service_client::HistoryServiceClient::new(daemon.channel().await);
            let page = history
                .list(wire::ListHistoryRequest {
                    limit: 50,
                    ..Default::default()
                })
                .await
                .unwrap()
                .into_inner();
            assert!(page.entries.is_empty());
            let cleared = history
                .clear(wire::ClearHistoryRequest { section: None })
                .await
                .unwrap()
                .into_inner();
            assert_eq!(cleared.deleted_entry_count, 0);
            assert!(!cleared.audio_cleanup_pending);
        });

        drop(client);
        daemon.stop();
    }

    #[test]
    fn history_health_reports_serving_when_open_and_not_serving_when_blocked() {
        use crate::ipc::{ClientError, HISTORY_HEALTH_SERVICE, Liveness, probe_daemon};

        let healthy = HostedDaemon::configured(|_| String::new());
        let Liveness::Ready(mut client) = probe_daemon(healthy.socket()).unwrap() else {
            panic!("healthy daemon should be ready");
        };
        client.check_service_ready(HISTORY_HEALTH_SERVICE).unwrap();
        drop(client);
        healthy.stop();

        let blocked = HostedDaemon::configured(|home| {
            let history = home.join(aria_voice::history::DIRECTORY);
            std::fs::create_dir_all(history.parent().unwrap()).unwrap();
            std::fs::write(&history, "not a directory").unwrap();
            String::new()
        });
        let Liveness::Ready(mut client) = probe_daemon(blocked.socket()).unwrap() else {
            panic!("daemon with blocked history still serves local RPCs");
        };
        assert!(matches!(
            client.check_service_ready(HISTORY_HEALTH_SERVICE),
            Err(ClientError::NotServing)
        ));
        drop(client);
        blocked.stop();
    }

    #[test]
    fn regenerating_a_missing_entry_is_not_found() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let client = client_runtime();

        client.block_on(async {
            let mut history =
                wire::history_service_client::HistoryServiceClient::new(daemon.channel().await);
            let refused = history
                .regenerate(wire::RegenerateHistoryRequest {
                    id: 1,
                    ..Default::default()
                })
                .await
                .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::NotFound);
        });

        drop(client);
        daemon.stop();
    }

    #[test]
    fn regenerating_with_an_unknown_engine_or_an_empty_language_is_invalid() {
        let daemon = HostedDaemon::configured(|_| String::new());
        let client = client_runtime();

        client.block_on(async {
            let mut history =
                wire::history_service_client::HistoryServiceClient::new(daemon.channel().await);
            for (engine, language) in [(Some("unknown"), None), (None, Some(""))] {
                let refused = history
                    .regenerate(wire::RegenerateHistoryRequest {
                        id: 1,
                        engine_id: engine.map(str::to_owned),
                        language: language.map(str::to_owned),
                    })
                    .await
                    .unwrap_err();
                assert_eq!(refused.code(), tonic::Code::InvalidArgument);
            }
        });

        drop(client);
        daemon.stop();
    }
}
