//! The system transcription service: wire translation over the daemon's
//! system transcription slot.

use std::io::{self, Read};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use aria_settings::rpc::RpcFailure;
use aria_voice::system_transcription::unsaved::{CopiedText, UnsavedError};
use aria_voice::system_transcription::{Answer, SessionFlow};
use tokio::sync::mpsc;
use tokio_stream::{Stream, wrappers::ReceiverStream};
use tonic::{Request, Response, Status};

use crate::ipc::protocol::{Follows, MicrophoneChange, SystemTranscriptionStart, UnsavedQuery};
use crate::ipc::wire;

use super::super::system_transcription::SystemTranscriptionState;

pub(in crate::daemon) struct SystemTranscriptionRpc {
    state: Arc<SystemTranscriptionState>,
}

impl SystemTranscriptionRpc {
    pub(in crate::daemon) fn new(state: Arc<SystemTranscriptionState>) -> Self {
        Self { state }
    }

    /// The slot itself, for shutdown: draining has to stop a live session on
    /// a blocking task, rather than leave it to a Drop that lands on the
    /// runtime's driver thread once the grace period is already spent.
    pub(in crate::daemon) fn state(&self) -> Arc<SystemTranscriptionState> {
        Arc::clone(&self.state)
    }
}

#[tonic::async_trait]
impl wire::system_transcription_service_server::SystemTranscriptionService
    for SystemTranscriptionRpc
{
    async fn start(
        &self,
        request: Request<wire::StartSystemTranscriptionRequest>,
    ) -> Result<Response<wire::StartSystemTranscriptionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/Start";
        let start = SystemTranscriptionStart::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || {
            let flow = match start.follows {
                Follows::Everything => SessionFlow::hearing_everything(),
                Follows::Calls => state.call_flow()?,
                Follows::AlertedCall(id) => state.alerted_flow(id)?,
            };
            state.start(start.output, start.notice, flow)
        })
        .await?
        {
            Ok(started) => {
                super::served(METHOD);
                Ok(Response::new(started.into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn stop(
        &self,
        _request: Request<wire::StopSystemTranscriptionRequest>,
    ) -> Result<Response<wire::StopSystemTranscriptionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/Stop";
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.stop()).await? {
            Ok(stopped) => {
                super::served(METHOD);
                Ok(Response::new(stopped.into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn get_status(
        &self,
        _request: Request<wire::GetSystemTranscriptionStatusRequest>,
    ) -> Result<Response<wire::GetSystemTranscriptionStatusResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/GetStatus";
        let state = Arc::clone(&self.state);
        let status = super::blocking(METHOD, move || state.status()).await?;
        // The app polls this, so info would fill the log.
        tracing::debug!(method = METHOD, status = "ok", "request served");
        Ok(Response::new(status.into()))
    }

    async fn list_unsaved(
        &self,
        request: Request<wire::ListUnsavedTranscriptsRequest>,
    ) -> Result<Response<wire::ListUnsavedTranscriptsResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/ListUnsaved";
        let query = UnsavedQuery::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || {
            state.unsaved(query.shows_sessions, &query.seen_deadlines, &query.text)
        })
        .await?
        {
            Ok(unsaved) => {
                super::served(METHOD);
                Ok(Response::new(unsaved.into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn read_unsaved(
        &self,
        request: Request<wire::ReadUnsavedTranscriptRequest>,
    ) -> Result<Response<wire::ReadUnsavedTranscriptResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/ReadUnsaved";
        let request = request.into_inner();
        let name = request.name;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.read_unsaved(&name)).await? {
            Ok(text) => {
                // The app reads this as the page opens, so info would fill the log.
                tracing::debug!(method = METHOD, status = "ok", "request served");
                Ok(Response::new(text.into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn discard_unsaved(
        &self,
        request: Request<wire::DiscardUnsavedTranscriptRequest>,
    ) -> Result<Response<wire::DiscardUnsavedTranscriptResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/DiscardUnsaved";
        let (name, copied) = <(String, Option<CopiedText>)>::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        let discard = move || state.discard_unsaved(&name, copied.as_ref());
        match super::blocking(METHOD, discard).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::DiscardUnsavedTranscriptResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn finish_session(
        &self,
        request: Request<wire::FinishSessionRequest>,
    ) -> Result<Response<wire::FinishSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/FinishSession";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.finish_session(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::FinishSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn restore_session(
        &self,
        request: Request<wire::RestoreSessionRequest>,
    ) -> Result<Response<wire::RestoreSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/RestoreSession";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.restore_session(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::RestoreSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn delete_session(
        &self,
        request: Request<wire::DeleteSessionRequest>,
    ) -> Result<Response<wire::DeleteSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/DeleteSession";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.delete_session(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::DeleteSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn pause_session(
        &self,
        request: Request<wire::PauseSessionRequest>,
    ) -> Result<Response<wire::PauseSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/PauseSession";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.pause(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::PauseSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn set_session_microphone(
        &self,
        request: Request<wire::SetSessionMicrophoneRequest>,
    ) -> Result<Response<wire::SetSessionMicrophoneResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/SetSessionMicrophone";
        let change = MicrophoneChange::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        let set =
            move || state.set_microphone(&change.session_id, change.is_wanted, change.deletes);
        match super::blocking(METHOD, set).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::SetSessionMicrophoneResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn continue_session(
        &self,
        request: Request<wire::ContinueSessionRequest>,
    ) -> Result<Response<wire::ContinueSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/ContinueSession";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.go_on(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::ContinueSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn answer_session(
        &self,
        request: Request<wire::AnswerSessionRequest>,
    ) -> Result<Response<wire::AnswerSessionResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/AnswerSession";
        let (session_id, question, answer) =
            <(String, u32, Answer)>::try_from(request.into_inner())
                .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.answer(&session_id, question, answer)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::AnswerSessionResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn turn_off_call_alerts(
        &self,
        request: Request<wire::TurnOffCallAlertsRequest>,
    ) -> Result<Response<wire::TurnOffCallAlertsResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/TurnOffCallAlerts";
        let id = request.into_inner().call_alert;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.turn_off_call_alerts(id)).await? {
            Ok(saved) => {
                super::served(METHOD);
                Ok(Response::new(wire::TurnOffCallAlertsResponse { saved }))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn get_transcript(
        &self,
        request: Request<wire::GetTranscriptRequest>,
    ) -> Result<Response<wire::GetTranscriptResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/GetTranscript";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.transcript(&session_id)).await? {
            Ok(answer) => {
                super::served(METHOD);
                Ok(Response::new((&answer).into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn rename_speaker(
        &self,
        request: Request<wire::RenameSpeakerRequest>,
    ) -> Result<Response<wire::RenameSpeakerResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/RenameSpeaker";
        let request = request.into_inner();
        let state = Arc::clone(&self.state);
        let rename =
            move || state.rename_speaker(&request.session_id, request.speaker_id, &request.name);
        match super::blocking(METHOD, rename).await? {
            Ok(answer) => {
                super::served(METHOD);
                Ok(Response::new((&answer).into()))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    async fn retry_final_pass(
        &self,
        request: Request<wire::RetryFinalPassRequest>,
    ) -> Result<Response<wire::RetryFinalPassResponse>, Status> {
        const METHOD: &str = "SystemTranscriptionService/RetryFinalPass";
        let session_id = request.into_inner().session_id;
        let state = Arc::clone(&self.state);
        match super::blocking(METHOD, move || state.retry_pass(&session_id)).await? {
            Ok(()) => {
                super::served(METHOD);
                Ok(Response::new(wire::RetryFinalPassResponse {}))
            }
            Err(failure) => Err(super::failed(METHOD, failure)),
        }
    }

    type ExportUnsavedStream = ExportStream;

    async fn export_unsaved(
        &self,
        request: Request<wire::ExportUnsavedTranscriptRequest>,
    ) -> Result<Response<Self::ExportUnsavedStream>, Status> {
        const METHOD: &str = "SystemTranscriptionService/ExportUnsaved";
        let (name, destination) = <(String, PathBuf)>::try_from(request.into_inner())
            .map_err(|error| super::invalid_request(METHOD, &error))?;
        let state = Arc::clone(&self.state);
        let source =
            match super::blocking(METHOD, move || state.export_unsaved(&name, &destination)).await?
            {
                Ok(source) => source,
                Err(failure) => return Err(super::failed(METHOD, failure)),
            };
        let (chunks, receiver) = mpsc::channel(EXPORT_CAPACITY);
        tokio::task::spawn_blocking(move || {
            let sent = send_chunks(source, |chunk| {
                chunks
                    .blocking_send(Ok(wire::ExportUnsavedTranscriptResponse { chunk }))
                    .is_ok()
            });
            match sent {
                Ok(Exported::Whole) => super::served(METHOD),
                Ok(Exported::Abandoned) => {
                    tracing::debug!(method = METHOD, "the caller left before the export ended");
                }
                Err(error) => {
                    let failure = RpcFailure::from(&UnsavedError::Io(error));
                    let _ = chunks.blocking_send(Err(super::failed(METHOD, failure)));
                }
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}

/// How much of a transcript one export message carries.
const EXPORT_CHUNK_BYTES: u64 = 64 * 1024;
/// Chunks queued for a slow caller, so one that stalls holds little memory.
const EXPORT_CAPACITY: usize = 4;

type ExportStream =
    Pin<Box<dyn Stream<Item = Result<wire::ExportUnsavedTranscriptResponse, Status>> + Send>>;

/// How an export ended without a read error.
#[derive(Debug, PartialEq, Eq)]
enum Exported {
    Whole,
    /// The caller stopped taking chunks, as when it hung up.
    Abandoned,
}

/// Reads `source` to its end, a chunk at a time, and hands each to `send`,
/// which says whether the caller took it.
fn send_chunks(
    mut source: impl Read,
    mut send: impl FnMut(Vec<u8>) -> bool,
) -> io::Result<Exported> {
    loop {
        let mut chunk = Vec::new();
        (&mut source)
            .take(EXPORT_CHUNK_BYTES)
            .read_to_end(&mut chunk)?;
        if chunk.is_empty() {
            return Ok(Exported::Whole);
        }
        if !send(chunk) {
            return Ok(Exported::Abandoned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::host::DaemonLifetime;
    use crate::daemon::system_transcription::state;
    use wire::system_transcription_service_server::SystemTranscriptionService as _;

    #[tokio::test]
    async fn a_list_that_names_too_many_sessions_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let service =
            SystemTranscriptionRpc::new(state(directory.path(), DaemonLifetime::OnDemand));
        let list = |count: usize| {
            service.list_unsaved(Request::new(wire::ListUnsavedTranscriptsRequest {
                seen_deadlines: vec!["2026-11-25T10-00-00Z-1a2b3c4d".to_owned(); count],
                ..Default::default()
            }))
        };

        assert!(list(1_000).await.is_ok());
        let refused = list(1_001).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    }

    #[test]
    fn an_export_sends_the_whole_file_in_bounded_chunks() {
        let text: Vec<u8> = (0..200 * 1024).map(|byte| (byte % 251) as u8).collect();
        let mut chunks = Vec::new();

        let exported = send_chunks(text.as_slice(), |chunk| {
            chunks.push(chunk);
            true
        })
        .unwrap();

        assert_eq!(exported, Exported::Whole);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.len() as u64 <= EXPORT_CHUNK_BYTES)
        );
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn an_export_stops_once_the_caller_leaves() {
        let text = vec![b'a'; 200 * 1024];
        let mut sent = 0;

        let exported = send_chunks(text.as_slice(), |_| {
            sent += 1;
            false
        })
        .unwrap();

        assert_eq!(exported, Exported::Abandoned);
        assert_eq!(sent, 1);
    }
}
