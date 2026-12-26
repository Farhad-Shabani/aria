use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;
use tonic::{Request, Response, Status};

use crate::daemon::inference::engine::Engine;
use crate::daemon::inference::identity::{self, Admission, ServerAccess};
use crate::daemon::inference::{
    IDLE_INPUT_TIMEOUT, OVERALL_TIMEOUT, QUEUE_CAPACITY, precedes_incomplete,
};
use crate::daemon::relay::presented;
use crate::inference::{Completion, Event, MAX_AUDIO_BYTES, MAX_AUDIO_MESSAGE_BYTES, Start};
use crate::ipc::wire;
use aria_kit::audio::{RecordingWriter, f32_from_pcm16};
use aria_settings::config::ServerEndpoint;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};

const GET_INFO: &str = "InferenceService/GetInfo";
const RECOGNIZE: &str = "InferenceService/Recognize";
const PAIR: &str = "InferencePairingService/Pair";
const INVITE: &str = "InferenceAdminService/Invite";
const REVOKE: &str = "InferenceAdminService/Revoke";

pub(in crate::daemon) struct InferenceRpc {
    engine: Arc<Engine>,
    access: Arc<ServerAccess>,
    jobs: TaskTracker,
}

impl InferenceRpc {
    pub(in crate::daemon) fn new(
        engine: Arc<Engine>,
        access: Arc<ServerAccess>,
        jobs: TaskTracker,
    ) -> Self {
        Self {
            engine,
            access,
            jobs,
        }
    }
}

#[tonic::async_trait]
impl wire::inference_service_server::InferenceService for InferenceRpc {
    type RecognizeStream =
        Pin<Box<dyn Stream<Item = Result<wire::InferenceResponse, Status>> + Send>>;
    async fn get_info(
        &self,
        request: Request<wire::InferenceInfoRequest>,
    ) -> Result<Response<wire::InferenceInfoResponse>, Status> {
        authenticate(GET_INFO, &self.access, &request)?;
        Ok(Response::new(self.engine.info().into()))
    }

    async fn recognize(
        &self,
        request: Request<tonic::Streaming<wire::InferenceRequest>>,
    ) -> Result<Response<Self::RecognizeStream>, Status> {
        let deadline = Instant::now()
            + request_timeout(&request).map_err(|failure| super::failed(RECOGNIZE, failure))?;
        let peer =
            presented(&request).ok_or_else(|| super::failed(RECOGNIZE, unauthenticated()))?;
        let admission = self
            .access
            .admit(peer)
            .map_err(|error| super::failed(RECOGNIZE, RpcFailure::from(error)))?;
        let cancel = admission.async_cancel().clone();
        let cancel_on_drop = cancel.clone().drop_guard();
        let mut requests = request.into_inner();
        let start = until(&cancel, deadline, read_start(&mut requests))
            .await
            .map_err(|failure| super::failed(RECOGNIZE, failure))?;
        let (prepared, input) = self
            .engine
            .prepare(start)
            .map_err(|failure| super::failed(RECOGNIZE, failure))?;
        let (events, updates) = mpsc::channel(QUEUE_CAPACITY);
        let (finish, terminal) = oneshot::channel();
        let engine = Arc::clone(&self.engine);
        let worker = self.jobs.spawn_blocking(move || {
            let result = engine.recognize(prepared, &events, &admission.blocking_cancel());
            (result, admission)
        });
        let supervising = cancel.clone();
        self.jobs.spawn(async move {
            let _cancel_on_exit = supervising.clone().drop_guard();
            let upload = supervise(&mut requests, input, worker);
            let _ = finish.send(until(&supervising, deadline, upload).await);
        });
        Ok(Response::new(Box::pin(Output::new(
            updates,
            terminal,
            cancel,
            cancel_on_drop,
        ))))
    }
}

/// Runs `operation` until it ends, `cancel` fires, or `deadline` passes.
async fn until<T>(
    cancel: &CancellationToken,
    deadline: Instant,
    operation: impl Future<Output = Result<T, RpcFailure>>,
) -> Result<T, RpcFailure> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancelled()),
        result = tokio::time::timeout_at(deadline, operation) => {
            result.map_err(|_| timeout("the inference request timed out"))?
        }
    }
}

async fn read_start<S>(requests: &mut S) -> Result<Start, RpcFailure>
where
    S: Stream<Item = Result<wire::InferenceRequest, Status>> + Unpin,
{
    let Some(wire::InferenceRequest {
        body: Some(wire::inference_request::Body::Start(start)),
    }) = next_request(requests).await?
    else {
        return Err(invalid("the first inference message must be Start"));
    };
    Start::try_from(start).map_err(|_| invalid("invalid inference opening"))
}

type Worker = JoinHandle<(Result<Completion, RpcFailure>, Admission)>;

/// Feeds the upload to the worker. A worker that fails first ends the call
/// without reading the rest of the upload.
async fn supervise<S>(
    requests: &mut S,
    input: RecordingWriter,
    mut worker: Worker,
) -> Result<Completion, RpcFailure>
where
    S: Stream<Item = Result<wire::InferenceRequest, Status>> + Unpin,
{
    let ingestion = collect(requests, input);
    tokio::pin!(ingestion);
    tokio::select! {
        biased;
        result = &mut ingestion => {
            result?;
            worker_result(worker.await)
        }
        result = &mut worker => worker_result(result),
    }
}

fn worker_result(
    result: Result<(Result<Completion, RpcFailure>, Admission), tokio::task::JoinError>,
) -> Result<Completion, RpcFailure> {
    let (result, _admission) = result.map_err(|_| {
        RpcFailure::new(
            RpcErrorCode::Internal,
            "the inference worker stopped unexpectedly",
        )
    })?;
    result
}

struct Output {
    updates: mpsc::Receiver<Event>,
    terminal: oneshot::Receiver<Result<Completion, RpcFailure>>,
    stage: Stage,
    cancel: CancellationToken,
    _cancel_on_drop: DropGuard,
}

enum Stage {
    Streaming,
    Draining(Result<Completion, RpcFailure>),
    Done,
}

impl Output {
    fn new(
        updates: mpsc::Receiver<Event>,
        terminal: oneshot::Receiver<Result<Completion, RpcFailure>>,
        cancel: CancellationToken,
        cancel_on_drop: DropGuard,
    ) -> Self {
        Self {
            updates,
            terminal,
            stage: Stage::Streaming,
            cancel,
            _cancel_on_drop: cancel_on_drop,
        }
    }
}

impl Stream for Output {
    type Item = Result<wire::InferenceResponse, Status>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Stage::Streaming = self.stage {
            if let Poll::Ready(result) = Pin::new(&mut self.terminal).poll(context) {
                self.updates.close();
                let result = result.unwrap_or_else(|_| {
                    Err(internal("the inference supervisor stopped unexpectedly"))
                });
                match result {
                    Err(error) if error.code != RpcErrorCode::TranscriptionIncomplete => {
                        self.stage = Stage::Done;
                        return Poll::Ready(Some(Err(super::failed(RECOGNIZE, error))));
                    }
                    terminal => self.stage = Stage::Draining(terminal),
                }
            } else if self.cancel.is_cancelled() {
                // Cancelled text must not escape before the failure that ends it.
                return Poll::Pending;
            }
        }
        if let Stage::Done = self.stage {
            return Poll::Ready(None);
        }
        while let Some(event) = std::task::ready!(self.updates.poll_recv(context)) {
            if !matches!(self.stage, Stage::Draining(Err(_))) || precedes_incomplete(&event) {
                return Poll::Ready(Some(Ok(event.into())));
            }
        }
        match std::mem::replace(&mut self.stage, Stage::Done) {
            Stage::Draining(result) => Poll::Ready(Some(
                result
                    .map(|transcript| Event::Complete(transcript).into())
                    .map_err(|error| super::failed(RECOGNIZE, error)),
            )),
            streaming => {
                self.stage = streaming;
                Poll::Pending
            }
        }
    }
}

async fn collect<S>(stream: &mut S, mut writer: RecordingWriter) -> Result<(), RpcFailure>
where
    S: Stream<Item = Result<wire::InferenceRequest, Status>> + Unpin,
{
    let mut bytes = 0usize;
    let mut stopped = false;
    while let Some(message) = next_request(stream).await? {
        if stopped {
            return Err(invalid("no message may follow inference Stop"));
        }
        match message.body {
            Some(wire::inference_request::Body::Audio(chunk)) => {
                if chunk.len() > MAX_AUDIO_MESSAGE_BYTES
                    || bytes.saturating_add(chunk.len()) > MAX_AUDIO_BYTES
                {
                    return Err(RpcFailure::new(
                        RpcErrorCode::PayloadTooLarge,
                        "inference audio exceeds its limit",
                    ));
                }
                if !chunk.len().is_multiple_of(2) {
                    return Err(invalid("inference audio ends inside a PCM sample"));
                }
                bytes += chunk.len();
                let samples: Vec<_> = chunk
                    .chunks_exact(2)
                    .map(|bytes| f32_from_pcm16(i16::from_le_bytes([bytes[0], bytes[1]])))
                    .collect();
                writer.push(&samples);
            }
            Some(wire::inference_request::Body::Stop(_)) => stopped = true,
            _ => return Err(invalid("expected inference audio or Stop")),
        }
    }
    if !stopped {
        return Err(invalid("inference upload ended without Stop"));
    }
    if bytes == 0 {
        return Err(invalid("inference audio is empty"));
    }
    writer.finish();
    Ok(())
}

/// The caller's gRPC deadline, capped at the server's own.
fn request_timeout<T>(request: &Request<T>) -> Result<Duration, RpcFailure> {
    let Some(value) = request.metadata().get("grpc-timeout") else {
        return Ok(OVERALL_TIMEOUT);
    };
    value
        .to_str()
        .ok()
        .and_then(grpc_timeout)
        .map(|duration| duration.min(OVERALL_TIMEOUT))
        .ok_or_else(|| invalid("invalid inference deadline"))
}

/// Parses gRPC's `grpc-timeout`: up to eight digits and a unit.
fn grpc_timeout(value: &str) -> Option<Duration> {
    if !(2..=9).contains(&value.len()) {
        return None;
    }
    let (amount, unit) = value.split_at(value.len() - 1);
    if !amount.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let amount: u64 = amount.parse().ok()?;
    Some(match unit {
        "H" => Duration::from_secs(amount * 3600),
        "M" => Duration::from_secs(amount * 60),
        "S" => Duration::from_secs(amount),
        "m" => Duration::from_millis(amount),
        "u" => Duration::from_micros(amount),
        "n" => Duration::from_nanos(amount),
        _ => return None,
    })
}

fn cancelled() -> RpcFailure {
    RpcFailure::new(RpcErrorCode::Cancelled, "inference was cancelled")
}

/// The next request, failing when the client goes quiet past the idle bound.
async fn next_request<S>(stream: &mut S) -> Result<Option<wire::InferenceRequest>, RpcFailure>
where
    S: Stream<Item = Result<wire::InferenceRequest, Status>> + Unpin,
{
    tokio::time::timeout(IDLE_INPUT_TIMEOUT, stream.next())
        .await
        .map_err(|_| timeout("the inference upload stalled"))?
        .transpose()
        .map_err(|status| {
            if matches!(
                status.code(),
                tonic::Code::OutOfRange | tonic::Code::ResourceExhausted
            ) {
                RpcFailure::new(
                    RpcErrorCode::PayloadTooLarge,
                    "inference audio exceeds its limit",
                )
            } else {
                RpcFailure::new(
                    RpcErrorCode::Cancelled,
                    "the inference upload was interrupted",
                )
            }
        })
}

pub(in crate::daemon) struct InferencePairingRpc {
    access: Arc<ServerAccess>,
    jobs: TaskTracker,
}

impl InferencePairingRpc {
    pub(in crate::daemon) fn new(access: Arc<ServerAccess>, jobs: TaskTracker) -> Self {
        Self { access, jobs }
    }
}

#[tonic::async_trait]
impl wire::inference_pairing_service_server::InferencePairingService for InferencePairingRpc {
    async fn pair(
        &self,
        request: Request<wire::InferencePairRequest>,
    ) -> Result<Response<wire::InferencePairResponse>, Status> {
        let peer = presented(&request).ok_or_else(|| super::failed(PAIR, unauthenticated()))?;
        let code = request.into_inner().code;
        let access = Arc::clone(&self.access);
        self.jobs
            .spawn_blocking(move || access.pair(peer, &code))
            .await
            .map_err(|_| super::failed(PAIR, internal("pairing stopped unexpectedly")))?
            .map_err(|error| super::failed(PAIR, RpcFailure::from(error)))?;
        super::served(PAIR);
        Ok(Response::new(wire::InferencePairResponse {}))
    }
}

pub(in crate::daemon) struct InferenceAdminRpc {
    access: Arc<ServerAccess>,
    jobs: TaskTracker,
}

impl InferenceAdminRpc {
    pub(in crate::daemon) fn new(access: Arc<ServerAccess>, jobs: TaskTracker) -> Self {
        Self { access, jobs }
    }
}

#[tonic::async_trait]
impl wire::inference_admin_service_server::InferenceAdminService for InferenceAdminRpc {
    async fn invite(
        &self,
        request: Request<wire::InferenceInviteRequest>,
    ) -> Result<Response<wire::InferenceInviteResponse>, Status> {
        let endpoint = ServerEndpoint::parse(&request.into_inner().endpoint)
            .ok_or(identity::Error::InvalidEndpoint)
            .map_err(|error| super::failed(INVITE, RpcFailure::from(error)))?;
        let invitation = self
            .access
            .issue(&endpoint)
            .map_err(|error| super::failed(INVITE, RpcFailure::from(error)))?;
        let invitation_json = invitation
            .into_json()
            .map_err(|error| super::failed(INVITE, RpcFailure::from(error)))?;
        super::served(INVITE);
        Ok(Response::new(wire::InferenceInviteResponse {
            invitation_json,
        }))
    }

    async fn revoke(
        &self,
        request: Request<wire::InferenceRevokeRequest>,
    ) -> Result<Response<wire::InferenceRevokeResponse>, Status> {
        let pin: [u8; 32] =
            request.into_inner().fingerprint.try_into().map_err(|_| {
                super::failed(REVOKE, invalid("a fingerprint must contain 32 bytes"))
            })?;
        let access = Arc::clone(&self.access);
        self.jobs
            .spawn_blocking(move || access.revoke(pin))
            .await
            .map_err(|_| super::failed(REVOKE, internal("revocation stopped unexpectedly")))?
            .map_err(|error| super::failed(REVOKE, RpcFailure::from(error)))?;
        super::served(REVOKE);
        Ok(Response::new(wire::InferenceRevokeResponse {}))
    }
}

/// Admits a call only from a client this server has paired.
pub(in crate::daemon) fn authenticate<T>(
    method: &'static str,
    access: &ServerAccess,
    request: &Request<T>,
) -> Result<(), Status> {
    match presented(request) {
        Some(pin) if access.contains(&pin) => Ok(()),
        _ => Err(super::failed(method, unauthenticated())),
    }
}

fn unauthenticated() -> RpcFailure {
    RpcFailure::new(
        RpcErrorCode::Unauthenticated,
        "pair this client with the inference server first",
    )
}

fn invalid(message: &'static str) -> RpcFailure {
    RpcFailure::new(RpcErrorCode::InvalidRequest, message)
}
fn timeout(message: &'static str) -> RpcFailure {
    RpcFailure::new(RpcErrorCode::OverallTimeout, message)
}
fn internal(message: &'static str) -> RpcFailure {
    RpcFailure::new(RpcErrorCode::Internal, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn stalled_uploads_fail_without_waiting_for_the_overall_deadline() {
        let began = tokio::time::Instant::now();
        let mut stalled = futures_util::stream::pending();
        let result = next_request(&mut stalled).await;
        assert_eq!(result.unwrap_err().code, RpcErrorCode::OverallTimeout);
        assert_eq!(began.elapsed(), IDLE_INPUT_TIMEOUT);
    }

    #[tokio::test]
    async fn transport_failure_is_not_a_successful_upload_end() {
        let mut interrupted = tokio_stream::iter([Err(Status::cancelled("private input"))]);
        let error = next_request(&mut interrupted).await.unwrap_err();
        assert_eq!(error.code, RpcErrorCode::Cancelled);
        assert!(!error.message.contains("private input"));

        let mut oversized = tokio_stream::iter([Err(Status::out_of_range("private input"))]);
        assert_eq!(
            next_request(&mut oversized).await.unwrap_err().code,
            RpcErrorCode::PayloadTooLarge
        );
    }
    #[test]
    fn streaming_deadlines_honor_all_grpc_units_and_the_server_cap() {
        for (value, expected) in [
            ("1H", OVERALL_TIMEOUT),
            ("2M", Duration::from_secs(120)),
            ("3S", Duration::from_secs(3)),
            ("4m", Duration::from_millis(4)),
            ("5u", Duration::from_micros(5)),
            ("6n", Duration::from_nanos(6)),
        ] {
            let mut request = Request::new(());
            request
                .metadata_mut()
                .insert("grpc-timeout", value.parse().unwrap());
            assert_eq!(request_timeout(&request).unwrap(), expected);
        }
        for value in ["", "1", "S", "1x", "-1S", "100000000S"] {
            let mut request = Request::new(());
            request
                .metadata_mut()
                .insert("grpc-timeout", value.parse().unwrap());
            assert!(request_timeout(&request).is_err());
        }
    }

    #[tokio::test]
    async fn a_full_output_queue_cannot_hide_the_terminal_failure() {
        let (events, updates) = mpsc::channel(QUEUE_CAPACITY);
        for _ in 0..QUEUE_CAPACITY {
            events
                .try_send(Event::Update {
                    update: aria_voice::stt::TranscriptUpdate::Provisional {
                        text: "private text".into(),
                        source_window: None,
                    },
                    retained_from: 0,
                    decoded_to: 0,
                    words_settled: false,
                    completed: None,
                })
                .unwrap();
        }
        let (finish, terminal) = oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut output = Output::new(
            updates,
            terminal,
            cancel.clone(),
            cancel.clone().drop_guard(),
        );
        assert!(
            finish
                .send(Err(RpcFailure::new(
                    RpcErrorCode::Busy,
                    "inference output is not being consumed"
                )))
                .is_ok()
        );
        assert_eq!(
            output.next().await.unwrap().unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
        assert!(output.next().await.is_none());
        drop(output);
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn incomplete_follows_the_finalized_prefix_but_not_the_preview() {
        use aria_voice::stt::{TranscriptSegment, TranscriptUpdate};

        let (events, updates) = mpsc::channel(3);
        let finalized =
            |text| TranscriptUpdate::Finalized(TranscriptSegment::new(text, None).unwrap());
        for update in [
            finalized("first"),
            TranscriptUpdate::Provisional {
                text: "disputed".into(),
                source_window: None,
            },
            finalized("second"),
        ] {
            events
                .try_send(Event::Update {
                    update,
                    retained_from: 0,
                    decoded_to: 160,
                    words_settled: false,
                    completed: None,
                })
                .unwrap();
        }
        drop(events);
        let (finish, terminal) = oneshot::channel();
        assert!(
            finish
                .send(Err(RpcFailure::new(
                    RpcErrorCode::TranscriptionIncomplete,
                    "unresolved speech"
                )))
                .is_ok()
        );
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut output = Output::new(updates, terminal, cancel.clone(), cancel.drop_guard());
        for expected in ["first", "second"] {
            let event = Event::try_from(output.next().await.unwrap().unwrap()).unwrap();
            assert!(matches!(
                event,
                Event::Update {
                    update: TranscriptUpdate::Finalized(segment),
                    completed: None,
                    ..
                } if segment.as_str() == expected
            ));
        }
        let status = output.next().await.unwrap().unwrap_err();
        assert_eq!(
            crate::ipc::protocol::rpc_failure(&status).unwrap().code,
            RpcErrorCode::TranscriptionIncomplete
        );
        assert!(output.next().await.is_none());
    }

    #[tokio::test]
    async fn completion_follows_every_buffered_update() {
        let (events, updates) = mpsc::channel(QUEUE_CAPACITY);
        events
            .try_send(Event::Update {
                update: aria_voice::stt::TranscriptUpdate::Provisional {
                    text: "words".into(),
                    source_window: None,
                },
                retained_from: 0,
                decoded_to: 0,
                words_settled: false,
                completed: None,
            })
            .unwrap();
        drop(events);
        let (finish, terminal) = oneshot::channel();
        assert!(
            finish
                .send(Ok(Completion {
                    text: "words".into(),
                    engine: "whisper".into()
                }))
                .is_ok()
        );
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let mut output = Output::new(updates, terminal, cancel.clone(), cancel.drop_guard());
        assert!(matches!(
            output.next().await.unwrap().unwrap().body,
            Some(wire::inference_response::Body::Update(_))
        ));
        assert!(matches!(
            output.next().await.unwrap().unwrap().body,
            Some(wire::inference_response::Body::Complete(_))
        ));
        assert!(output.next().await.is_none());
    }
    #[tokio::test]
    async fn a_failed_upload_wakes_its_reader() {
        let (mut reader, writer) = aria_kit::audio::Recording::open();
        let mut requests = tokio_stream::iter([
            Ok(wire::InferenceRequest {
                body: Some(wire::inference_request::Body::Audio(vec![1, 0])),
            }),
            Ok(wire::InferenceRequest {
                body: Some(wire::inference_request::Body::Stop(wire::InferenceStop {})),
            }),
            Err(Status::cancelled("private transport failure")),
        ]);
        let error = collect(&mut requests, writer).await.unwrap_err();
        assert_eq!(error.code, RpcErrorCode::Cancelled);
        assert!(reader.fill().is_err());
    }
    #[tokio::test]
    async fn cancellation_holds_buffered_text_until_the_terminal_failure_arrives() {
        let (events, updates) = mpsc::channel(QUEUE_CAPACITY);
        events
            .try_send(Event::Update {
                update: aria_voice::stt::TranscriptUpdate::Provisional {
                    text: "private words".into(),
                    source_window: None,
                },
                retained_from: 0,
                decoded_to: 0,
                words_settled: false,
                completed: None,
            })
            .unwrap();
        let (finish, terminal) = oneshot::channel();
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut output = Output::new(
            updates,
            terminal,
            cancel.clone(),
            cancel.clone().drop_guard(),
        );
        cancel.cancel();
        let mut context = Context::from_waker(std::task::Waker::noop());
        assert!(Pin::new(&mut output).poll_next(&mut context).is_pending());
        assert!(finish.send(Err(cancelled())).is_ok());
        assert_eq!(
            output.next().await.unwrap().unwrap_err().code(),
            tonic::Code::Cancelled
        );
        assert!(output.next().await.is_none());
    }
}
