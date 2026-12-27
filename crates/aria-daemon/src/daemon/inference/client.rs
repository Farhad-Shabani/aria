use aria_primitives::Cause;
use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use aria_kit::audio::{CaptureError, RecordingReader, pcm16_from_f32};
use aria_kit::backend::BackendError;
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    OperationProgress, OperationSource, OperationStep, TranscriptUpdate,
};
use tonic::transport::Channel;

use super::identity::{self, ClientIdentity, MAX_DOCUMENT_BYTES};
use super::pairing::Forgotten;
use super::{
    OUTPUT_POLL, OUTPUT_STALL_TIMEOUT, OVERALL_TIMEOUT, Paths, QUEUE_CAPACITY, precedes_incomplete,
    tls,
};
use crate::inference::{
    Completion, Event, Info, MAX_AUDIO_SAMPLES, MAX_AUDIO_SECONDS, MAX_RESPONSE_BYTES,
    MAX_TEXT_BYTES, Start, Strategy,
};
use crate::ipc::protocol;
use crate::ipc::wire;
use aria_primitives::local_socket::LocalSocketError;
use aria_primitives::private_document::DocumentError;
use aria_settings::rpc::RpcErrorCode;
use aria_voice::config::PairingId;
use aria_voice::stt::{Hypothesis, Language, Recognizer, Transcription, TranscriptionError, Whole};

pub(super) const ADMIN_TIMEOUT: Duration = Duration::from_secs(10);
const CANCEL_POLL: Duration = Duration::from_millis(25);
/// 100 ms of audio per message.
const AUDIO_CHUNK_SAMPLES: u64 = 1600;

#[derive(Debug, thiserror::Error)]
pub enum RemoteClientError {
    #[error("cannot load the remote settings")]
    Config(#[source] aria_settings::config::ConfigError),
    #[error("cannot prepare remote client storage")]
    Storage(#[source] Cause),
    #[error("another pairing operation is active or its lock is unavailable")]
    PairingLock(#[source] LocalSocketError),
    #[error("remote invitation is invalid or exceeds {} KiB", MAX_DOCUMENT_BYTES / 1024)]
    Invitation(#[source] Cause),
    #[error(
        "remote endpoint must be an HTTPS origin without credentials, path, query, or fragment"
    )]
    InvalidEndpoint,
    #[error("client fingerprint must be 64 hexadecimal digits")]
    InvalidFingerprint,
    #[error("remote identity is missing, invalid or not paired with this endpoint")]
    Identity(#[source] identity::Error),
    /// The server's verdict on its own write.
    #[error(
        "remote trust was written but durability is unconfirmed; pair again before relying on it"
    )]
    DurabilityUnconfirmed,
    /// This machine's write of the server pin.
    #[error(
        "remote trust was written but durability is unconfirmed; pair again before relying on it"
    )]
    PinUnconfirmed(#[source] DocumentError),
    #[error(
        "remote revocation durability is unconfirmed; repair persistence before relying on it across restart"
    )]
    RevocationUnconfirmed,
    #[error(
        "the pairing was removed, but the disk did not confirm it; forget again ({})",
        forgotten.revoke_hint()
    )]
    ForgetUnconfirmed {
        forgotten: Forgotten,
        #[source]
        source: io::Error,
    },
    #[error("cannot start the remote client runtime")]
    Runtime(#[source] io::Error),
    /// No verdict arrived. A failed handshake keeps its cause; a status stays
    /// out, because its message is the server's and untrusted.
    #[error("cannot establish the authenticated remote connection")]
    Connection(#[source] Option<tonic::transport::Error>),
    #[error("remote operation failed ({0})")]
    Rpc(RpcErrorCode),
    #[error("remote operation timed out")]
    Timeout,
    #[error("remote operation was cancelled")]
    Cancelled,
    #[error("remote server does not provide the selected engine or recognition strategy")]
    Unsupported,
    /// The messages decode but break the stream's invariants.
    #[error("remote response is invalid")]
    Response,
    #[error("remote response is invalid")]
    Decode(#[source] Cause),
    #[error("remote audio exceeds {MAX_AUDIO_SECONDS} seconds")]
    AudioTooLong,
    #[error("cannot read audio for remote recognition")]
    Audio(#[source] CaptureError),
    /// The recording released audio the server must receive.
    #[error("cannot read audio for remote recognition")]
    PartialAudio,
    #[error("remote output was not consumed in time")]
    Backpressure,
}

impl RemoteClientError {
    pub(super) fn storage(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Storage(Box::new(error))
    }

    pub(super) fn invitation(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Invitation(Box::new(error))
    }

    pub(super) fn decode(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Decode(Box::new(error))
    }
}

#[derive(Clone)]
pub(crate) struct RemoteRecognizer {
    connection: Arc<Connection>,
    required_engine: Option<&'static str>,
}

/// What the server runs, as one operation found it.
struct Binding {
    engine: &'static str,
    strategy: Strategy,
    full_context: bool,
}

/// Shared by every operation on a recognizer, so a press reuses one
/// handshake.
struct Connection {
    channel: Channel,
    runtime: RemoteRuntime,
}

/// Shut down without waiting, because the last recognizer may be dropped
/// inside another runtime.
struct RemoteRuntime {
    handle: tokio::runtime::Handle,
    runtime: Option<tokio::runtime::Runtime>,
}

impl RemoteRuntime {
    fn new() -> Result<Self, RemoteClientError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("aria-remote")
            .enable_all()
            .build()
            .map_err(RemoteClientError::Runtime)?;
        Ok(Self {
            handle: runtime.handle().clone(),
            runtime: Some(runtime),
        })
    }
}

impl Drop for RemoteRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl RemoteRecognizer {
    /// Opens the pinned server without the network. Each operation asks the
    /// server what it runs, so a server that is down or changed fails only
    /// that operation.
    pub(crate) fn open(home: &Path) -> Result<Self, TranscriptionError> {
        Self::open_pinned(home).map_err(recognition_error)
    }

    /// Opens only `pairing`, so an engine never sends audio under a pairing
    /// other than the one it is known by.
    pub(crate) fn open_matching(
        home: &Path,
        pairing: Option<&PairingId>,
    ) -> Result<Self, TranscriptionError> {
        let identity = Self::identity(home).map_err(recognition_error)?;
        if super::pairing_id_of(&identity).ok().as_ref() != pairing {
            return Err(recognition_error(RemoteClientError::Identity(
                identity::Error::PairingMoved,
            )));
        }
        Self::connect(&identity).map_err(recognition_error)
    }

    fn open_pinned(home: &Path) -> Result<Self, RemoteClientError> {
        Self::connect(&Self::identity(home)?)
    }

    fn identity(home: &Path) -> Result<ClientIdentity, RemoteClientError> {
        ClientIdentity::open(&Paths::in_home(home).client_identity()).map_err(identity_error)
    }

    fn connect(identity: &ClientIdentity) -> Result<Self, RemoteClientError> {
        let server = identity.pinned_server().map_err(identity_error)?;
        let credentials = identity.credentials().map_err(identity_error)?;
        let endpoint = tls::endpoint(&credentials, server)
            .map_err(|error| RemoteClientError::Identity(error.into()))?;
        Self::from_endpoint(endpoint)
    }

    #[cfg(test)]
    fn open_with_keepalive(
        home: &Path,
        interval: Duration,
        timeout: Duration,
    ) -> Result<Self, RemoteClientError> {
        let identity = Self::identity(home)?;
        let server = identity.pinned_server().map_err(identity_error)?;
        let credentials = identity.credentials().map_err(identity_error)?;
        // Keeps `tls::endpoint`'s `keep_alive_while_idle(true)` intact so tests
        // fail if idle keepalive is ever removed.
        let endpoint = tls::endpoint(&credentials, server)
            .map_err(|error| RemoteClientError::Identity(error.into()))?
            .http2_keep_alive_interval(interval)
            .keep_alive_timeout(timeout);
        Self::from_endpoint(endpoint)
    }

    fn from_endpoint(endpoint: tonic::transport::Endpoint) -> Result<Self, RemoteClientError> {
        let runtime = RemoteRuntime::new()?;
        let channel = {
            let _runtime = runtime.handle.enter();
            endpoint.connect_lazy()
        };
        Ok(Self {
            connection: Arc::new(Connection { channel, runtime }),
            required_engine: None,
        })
    }

    /// Refuses operations on a server that runs anything but `engine`.
    pub(crate) fn require_engine(self, engine: &str) -> Result<Self, TranscriptionError> {
        let engine = aria_settings::config::backend::local(engine)
            .ok_or_else(|| recognition_error(RemoteClientError::Unsupported))?;
        Ok(Self {
            required_engine: Some(engine),
            ..self
        })
    }

    fn bind(&self, incremental: bool, cancel: &CancelToken) -> Result<Binding, RemoteClientError> {
        let channel = self.connection.channel.clone();
        let info =
            self.connection
                .runtime
                .handle
                .block_on(bounded(cancel, ADMIN_TIMEOUT, async {
                    let response = inference_client(channel)
                        .get_info(wire::InferenceInfoRequest {})
                        .await
                        .map_err(rpc_error)?;
                    Info::try_from(response.into_inner()).map_err(RemoteClientError::decode)
                }))?;
        let engine = aria_settings::config::backend::local(&info.engine)
            .ok_or(RemoteClientError::Unsupported)?;
        if self
            .required_engine
            .is_some_and(|required| required != engine)
        {
            return Err(RemoteClientError::Unsupported);
        }
        Ok(Binding {
            engine,
            strategy: if incremental {
                info.strategy
            } else {
                Strategy::Whole
            },
            full_context: info.full_context,
        })
    }
}

fn inference_client(
    channel: Channel,
) -> wire::inference_service_client::InferenceServiceClient<Channel> {
    wire::inference_service_client::InferenceServiceClient::new(channel)
        .max_decoding_message_size(MAX_RESPONSE_BYTES)
}

/// Uploads `recording` while forwarding validated updates to `output`.
async fn stream(
    channel: Channel,
    start: Start,
    recording: RecordingReader,
    output: &mpsc::SyncSender<Event>,
) -> Result<(), RemoteClientError> {
    let (requests, outgoing) = tokio::sync::mpsc::channel(QUEUE_CAPACITY);
    let progress = UploadProgress::default();
    let validator = ResponseValidator::new(start.engine.clone());
    let uploading = upload(start, recording, requests, &progress);
    let receiving = receive(channel, outgoing, validator, &progress, output);
    let ((), terminal) = tokio::try_join!(uploading, receiving)?;
    for event in terminal {
        send_event(output, event).await?;
    }
    Ok(())
}

#[derive(Default)]
struct UploadProgress {
    sent: AtomicU64,
    finished: AtomicBool,
}

async fn receive(
    channel: Channel,
    outgoing: tokio::sync::mpsc::Receiver<wire::InferenceRequest>,
    mut validator: ResponseValidator,
    progress: &UploadProgress,
    output: &mpsc::SyncSender<Event>,
) -> Result<Vec<Event>, RemoteClientError> {
    let mut request = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(outgoing));
    request.set_timeout(OVERALL_TIMEOUT);
    let mut responses = inference_client(channel)
        .recognize(request)
        .await
        .map_err(rpc_error)?
        .into_inner();
    while let Some(response) = responses.message().await.map_err(rpc_error)? {
        let event = Event::try_from(response).map_err(RemoteClientError::decode)?;
        let sent = progress.sent.load(Ordering::Acquire);
        let uploaded = progress.finished.load(Ordering::Acquire);
        match validator.accept(event, sent, uploaded)? {
            Accepted::Forward(event) => send_event(output, event).await?,
            Accepted::Held => {}
            Accepted::Finished(terminal) => {
                if responses.message().await.map_err(rpc_error)?.is_some() {
                    return Err(RemoteClientError::Response);
                }
                return Ok(terminal);
            }
        }
    }
    Err(RemoteClientError::Response)
}

async fn send_event(
    output: &mpsc::SyncSender<Event>,
    mut event: Event,
) -> Result<(), RemoteClientError> {
    let deadline = tokio::time::Instant::now() + OUTPUT_STALL_TIMEOUT;
    loop {
        match output.try_send(event) {
            Ok(()) => return Ok(()),
            Err(mpsc::TrySendError::Disconnected(_)) => return Err(RemoteClientError::Cancelled),
            Err(mpsc::TrySendError::Full(pending)) => event = pending,
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(RemoteClientError::Backpressure);
        }
        tokio::time::sleep(OUTPUT_POLL).await;
    }
}

/// Checks one response stream against what was uploaded and what came
/// before. Per-message bounds are already enforced by the protocol layer.
struct ResponseValidator {
    engine: String,
    finalized: String,
    retained_from: u64,
    decoded_to: u64,
    claim: Option<Claim>,
}

/// A completed transcript the server announced before its tail arrived.
struct Claim {
    transcript: Completion,
    held: Vec<Event>,
}

enum Accepted {
    Forward(Event),
    Held,
    Finished(Vec<Event>),
}

impl ResponseValidator {
    fn new(engine: impl Into<String>) -> Self {
        Self {
            engine: engine.into(),
            finalized: String::new(),
            retained_from: 0,
            decoded_to: 0,
            claim: None,
        }
    }

    fn accept(
        &mut self,
        event: Event,
        sent: u64,
        uploaded: bool,
    ) -> Result<Accepted, RemoteClientError> {
        match event {
            Event::Update {
                update,
                retained_from,
                decoded_to,
                words_settled,
                completed,
            } => self.check_update(
                update,
                retained_from,
                decoded_to,
                words_settled,
                completed.map(|claim| *claim),
                sent,
            ),
            Event::Complete(transcript) => self.check_complete(transcript, uploaded),
        }
    }

    fn check_update(
        &mut self,
        update: TranscriptUpdate,
        retained_from: u64,
        decoded_to: u64,
        words_settled: bool,
        completed: Option<Completion>,
        sent: u64,
    ) -> Result<Accepted, RemoteClientError> {
        valid(
            self.retained_from <= retained_from
                && self.decoded_to <= decoded_to
                && decoded_to <= sent,
        )?;
        let unchecked_from = if self.claim.is_some() {
            self.finalized.len()
        } else {
            0
        };
        match &update {
            TranscriptUpdate::Finalized(segment) => {
                valid(segment.span().is_none_or(|span| {
                    span.start >= self.retained_from && span.end <= decoded_to
                }))?;
                self.append(segment.as_str())?;
            }
            TranscriptUpdate::Provisional { .. } => {
                valid(self.claim.is_none() && completed.is_none())?;
            }
        }
        self.retained_from = retained_from;
        self.decoded_to = decoded_to;
        if let Some(transcript) = completed {
            self.claim(transcript)?;
        }
        let event = Event::Update {
            update,
            retained_from,
            decoded_to,
            words_settled,
            completed: None,
        };
        match &mut self.claim {
            Some(claim) => {
                valid(claim.extends(&self.finalized, unchecked_from))?;
                valid(!words_settled || claim.transcript.text.len() == self.finalized.len())?;
                claim.held.push(event);
                Ok(Accepted::Held)
            }
            None => Ok(Accepted::Forward(event)),
        }
    }

    fn append(&mut self, segment: &str) -> Result<(), RemoteClientError> {
        if !self.finalized.is_empty() {
            self.finalized.push(' ');
        }
        self.finalized.push_str(segment);
        valid(self.finalized.len() <= MAX_TEXT_BYTES)
    }

    fn claim(&mut self, transcript: Completion) -> Result<(), RemoteClientError> {
        valid(transcript.engine == self.engine && !transcript.text.trim().is_empty())?;
        match &self.claim {
            Some(claim) => valid(claim.transcript.text == transcript.text),
            None => {
                self.claim = Some(Claim {
                    transcript,
                    held: Vec::new(),
                });
                Ok(())
            }
        }
    }

    /// Complete must repeat exactly the finalized text, after the whole upload.
    /// The first held update carries the claim, so delivery sees it once.
    fn check_complete(
        &mut self,
        transcript: Completion,
        uploaded: bool,
    ) -> Result<Accepted, RemoteClientError> {
        valid(
            uploaded
                && transcript.engine == self.engine
                && !transcript.text.is_empty()
                && transcript.text == self.finalized,
        )?;
        let mut terminal = match self.claim.take() {
            Some(claim) => {
                valid(claim.transcript.text == transcript.text)?;
                claim.held
            }
            None => Vec::new(),
        };
        if let Some(Event::Update { completed, .. }) = terminal.first_mut() {
            *completed = Some(Box::new(transcript.clone()));
        }
        terminal.push(Event::Complete(transcript));
        Ok(Accepted::Finished(terminal))
    }
}

impl Claim {
    /// The finalized text from `unchecked_from` on is a prefix of the claim,
    /// ending on a word boundary.
    fn extends(&self, finalized: &str, unchecked_from: usize) -> bool {
        let claimed = &self.transcript.text;
        claimed.get(unchecked_from..finalized.len()) == Some(&finalized[unchecked_from..])
            && claimed
                .as_bytes()
                .get(finalized.len())
                .is_none_or(|&next| next == b' ')
    }
}

fn valid(condition: bool) -> Result<(), RemoteClientError> {
    if condition {
        Ok(())
    } else {
        Err(RemoteClientError::Response)
    }
}

struct Session {
    events: Receiver<Event>,
    result: Receiver<Result<(), RemoteClientError>>,
    after_prefix: Option<RpcErrorCode>,
    stop: CancelToken,
}

impl Session {
    fn start(
        connection: &Connection,
        start: Start,
        recording: RecordingReader,
        cancel: CancelToken,
    ) -> Self {
        let (output, events) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (finished, result) = mpsc::sync_channel(1);
        let stop = CancelToken::new();
        let stopped = stop.clone();
        let channel = connection.channel.clone();
        connection.runtime.handle.spawn(async move {
            let cancel =
                CancelToken::from_fn(move || cancel.is_cancelled() || stopped.is_cancelled());
            let result = bounded(
                &cancel,
                OVERALL_TIMEOUT,
                stream(channel, start, recording, &output),
            )
            .await;
            let _ = finished.send(result);
        });
        Self {
            events,
            result,
            after_prefix: None,
            stop,
        }
    }

    fn next(&mut self, cancel: &CancelToken) -> Result<Event, RemoteClientError> {
        loop {
            if cancel.is_cancelled() {
                return Err(RemoteClientError::Cancelled);
            }
            if let Ok(Err(error)) = self.result.try_recv() {
                match error {
                    RemoteClientError::Rpc(code @ RpcErrorCode::TranscriptionIncomplete) => {
                        self.after_prefix = Some(code);
                    }
                    error => return Err(error),
                }
            }
            if let Some(code) = self.after_prefix {
                return self
                    .events
                    .try_iter()
                    .find(precedes_incomplete)
                    .ok_or(RemoteClientError::Rpc(code));
            }
            match self.events.recv_timeout(CANCEL_POLL) {
                Ok(event) => return Ok(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(match self.result.try_recv() {
                        Ok(Err(error)) => error,
                        _ => RemoteClientError::Response,
                    });
                }
            }
        }
    }

    /// The next update the operation exposes. The device reader is filled at
    /// least through the server's decoded position, so local VAD and history
    /// cover the audio the server judged.
    fn step(
        &mut self,
        recording: &mut RecordingReader,
        previews: bool,
        cancel: &CancelToken,
    ) -> Result<OperationProgress, TranscriptionError> {
        loop {
            match self.next(cancel).map_err(recognition_error)? {
                Event::Update {
                    update: TranscriptUpdate::Provisional { .. },
                    ..
                } if !previews => {}
                Event::Update {
                    update,
                    retained_from,
                    decoded_to,
                    words_settled,
                    completed,
                } => {
                    recording
                        .fill_available()
                        .map_err(TranscriptionError::Capture)?;
                    if completed.is_some() {
                        recording.fill().map_err(TranscriptionError::Capture)?;
                    } else {
                        recording
                            .fill_through(decoded_to)
                            .map_err(TranscriptionError::Capture)?;
                    }
                    let completed = completed
                        .map(|transcript| aria_voice::stt::Transcript::new(transcript.text))
                        .transpose()?;
                    return Ok(OperationProgress {
                        step: OperationStep::Update {
                            update,
                            retained_from,
                            decoded_to,
                            completed,
                        },
                        words_settled,
                    });
                }
                Event::Complete(transcript) => {
                    recording.fill().map_err(TranscriptionError::Capture)?;
                    let end = recording.held_to();
                    return Ok(OperationProgress {
                        step: OperationStep::Complete {
                            transcript: aria_voice::stt::Transcript::new(transcript.text)?,
                            retained_from: end,
                            decoded_to: end,
                        },
                        words_settled: true,
                    });
                }
            }
        }
    }
}

/// Waits for the worker, so no upload outlives the operation that owns it.
impl Drop for Session {
    fn drop(&mut self) {
        self.stop.cancel();
        let _ = self.result.recv();
    }
}

impl Recognizer for RemoteRecognizer {
    fn validate_language(
        &self,
        _language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if cancel.is_cancelled() {
            Err(TranscriptionError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// One bounded input, run as a whole-recording operation on the server.
    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        let mut recording = RecordingReader::from_samples(samples);
        Transcription::<_, Whole>::delegated(self.clone())
            .transcribe_with(&mut recording, language, cancel)
            .map(|transcript| Hypothesis::new(transcript.into_text()))
    }

    /// The server runs the operation. Its session opens on the first step,
    /// from a window fork, so audio captured before then is uploaded once.
    fn open_operation(
        &self,
        language: &Language,
        incremental: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        let binding = self.bind(incremental, cancel).map_err(recognition_error)?;
        let language = language.clone();
        let connection = Arc::clone(&self.connection);
        let cancel = cancel.clone();
        let mut session = None;
        Ok(Some(OperationSource::with_progress(
            binding.engine,
            move |recording, options| {
                session
                    .get_or_insert_with(|| {
                        let strategy = if options.prefer_full_context && binding.full_context {
                            Strategy::Whole
                        } else {
                            binding.strategy
                        };
                        Session::start(
                            &connection,
                            Start {
                                engine: binding.engine.to_owned(),
                                language: language.clone(),
                                strategy,
                                accepts_inferred_sources: true,
                            },
                            recording.fork_window(),
                            cancel.clone(),
                        )
                    })
                    .step(recording, options.previews, &cancel)
            },
        )))
    }
}

fn recognition_error(error: RemoteClientError) -> TranscriptionError {
    match error {
        RemoteClientError::Cancelled => TranscriptionError::Cancelled,
        RemoteClientError::Rpc(RpcErrorCode::NoSpeech) => TranscriptionError::NoSpeech,
        RemoteClientError::Rpc(RpcErrorCode::TranscriptionIncomplete) => {
            TranscriptionError::incomplete(None)
        }
        error @ (RemoteClientError::Config(_)
        | RemoteClientError::Storage(_)
        | RemoteClientError::PairingLock(_)
        | RemoteClientError::Invitation(_)
        | RemoteClientError::InvalidEndpoint
        | RemoteClientError::InvalidFingerprint
        | RemoteClientError::Identity(_)
        | RemoteClientError::DurabilityUnconfirmed
        | RemoteClientError::PinUnconfirmed(_)
        | RemoteClientError::RevocationUnconfirmed
        | RemoteClientError::ForgetUnconfirmed { .. }
        | RemoteClientError::Runtime(_)
        | RemoteClientError::Connection(_)
        | RemoteClientError::Rpc(_)
        | RemoteClientError::Timeout
        | RemoteClientError::Unsupported
        | RemoteClientError::Response
        | RemoteClientError::Decode(_)
        | RemoteClientError::AudioTooLong
        | RemoteClientError::Audio(_)
        | RemoteClientError::PartialAudio
        | RemoteClientError::Backpressure) => TranscriptionError::Inference {
            backend: "remote",
            source: BackendError::engine(error),
        },
    }
}

async fn upload(
    start: Start,
    mut recording: RecordingReader,
    requests: tokio::sync::mpsc::Sender<wire::InferenceRequest>,
    progress: &UploadProgress,
) -> Result<(), RemoteClientError> {
    use wire::inference_request::Body;
    if recording.held_from() != 0 {
        return Err(RemoteClientError::PartialAudio);
    }
    // Tonic can drop the request body before delivering the server's failure.
    // Leave the verdict to `receive`; only an accepted Stop allows Complete.
    let send = |body| requests.send(wire::InferenceRequest { body: Some(body) });
    if send(Body::Start(start.into())).await.is_err() {
        return Ok(());
    }
    let mut position = 0;
    loop {
        recording
            .fill_available()
            .map_err(RemoteClientError::Audio)?;
        if recording.held_to() > MAX_AUDIO_SAMPLES {
            return Err(RemoteClientError::AudioTooLong);
        }
        while position < recording.held_to() {
            let end = (position + AUDIO_CHUNK_SAMPLES).min(recording.held_to());
            let bytes = recording
                .span(position..end)
                .iter()
                .flat_map(|sample| pcm16_from_f32(*sample).to_le_bytes())
                .collect();
            if send(Body::Audio(bytes)).await.is_err() {
                return Ok(());
            }
            progress.sent.store(end, Ordering::Release);
            position = end;
        }
        recording.release_before(position);
        if recording.reached_end() {
            if send(Body::Stop(wire::InferenceStop {})).await.is_ok() {
                progress.finished.store(true, Ordering::Release);
            }
            return Ok(());
        }
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

pub(super) fn run<T>(
    future: impl Future<Output = Result<T, RemoteClientError>>,
) -> Result<T, RemoteClientError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(RemoteClientError::Runtime)?;
    let result = runtime.block_on(future);
    runtime.shutdown_background();
    result
}

pub(super) async fn bounded<T>(
    cancel: &CancelToken,
    timeout: Duration,
    future: impl Future<Output = Result<T, RemoteClientError>>,
) -> Result<T, RemoteClientError> {
    if cancel.is_cancelled() {
        return Err(RemoteClientError::Cancelled);
    }
    let cancelled = async {
        loop {
            tokio::time::sleep(CANCEL_POLL).await;
            if cancel.is_cancelled() {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        () = cancelled => Err(RemoteClientError::Cancelled),
        result = tokio::time::timeout(timeout, future) => result.map_err(|_| RemoteClientError::Timeout)?,
    }
}

pub(super) fn identity_error(error: identity::Error) -> RemoteClientError {
    match error {
        identity::Error::DurabilityUnconfirmed(source) => RemoteClientError::PinUnconfirmed(source),
        error => RemoteClientError::Identity(error),
    }
}

pub(super) fn rpc_error(status: tonic::Status) -> RemoteClientError {
    match protocol::rpc_failure(&status).map(|failure| failure.code) {
        Some(RpcErrorCode::Cancelled) => RemoteClientError::Cancelled,
        Some(RpcErrorCode::DurabilityUnconfirmed) => RemoteClientError::DurabilityUnconfirmed,
        Some(code) => RemoteClientError::Rpc(code),
        None => RemoteClientError::Connection(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::inference::host::tests::{Fixture, Observed};
    use aria_kit::audio::Recording;
    use aria_kit::transcription::{Cadence, TimedWord, TranscriptSegment};
    use aria_voice::stt::{Stream, Streaming, WindowOpening};

    #[tokio::test]
    async fn live_native_words_arrive_before_stop_and_use_one_server_stream() {
        let server = Fixture::start().await;
        let client = server.paired_client().await;
        let observed = Arc::clone(&server.observed);
        let (mut recording, mut writer) = Recording::open();
        writer.push(&[0.5; 320]);
        let (first, received) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            let transcription = Transcription::<_, Streaming>::delegated(client.recognizer());
            let mut operation = transcription.start(&Language::Automatic).unwrap();
            assert_eq!(operation.served_by(), Some("whisper"));
            let segment = operation.next_finalized(&mut recording).unwrap().unwrap();
            assert!(!recording.reached_end());
            assert_eq!(segment.span(), None);
            assert_eq!(segment.word_spans(), None);
            assert_eq!(segment.source_window(), Some(0..160));
            first.send(segment.into_text()).unwrap();
            let transcript = operation.finish(&mut recording).unwrap();
            assert!(recording.reached_end());
            transcript.into_text()
        });
        let first = tokio::time::timeout(Duration::from_secs(3), received)
            .await
            .unwrap()
            .unwrap();
        assert!(first.contains("native"));
        writer.finish();
        let text = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert!(text.starts_with(&first));
        assert_eq!(observed.native.load(Ordering::SeqCst), 1);
        assert_eq!(observed.calls.load(Ordering::SeqCst), 0);
        server.stop().await;
    }

    #[tokio::test]
    async fn an_incomplete_stream_returns_its_prefix_while_capture_is_open() {
        use aria_kit::transcription::{ChunkStream, Emitted};

        struct Interrupted;
        impl Recognizer for Interrupted {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                panic!("the native decoder owns this recording")
            }

            fn open_stream(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
                Ok(Some(Box::new(Decoder(Some("stable disputed")))))
            }
        }

        struct Decoder(Option<&'static str>);
        impl ChunkStream for Decoder {
            fn chunk_samples(&self) -> usize {
                160
            }

            fn feed(&mut self, _: &[f32]) -> Result<Emitted, TranscriptionError> {
                let Some(text) = self.0.take() else {
                    let review = TranscriptSegment::new("disputed", Some(160..320)).unwrap();
                    return Err(TranscriptionError::incomplete(Some(review)));
                };
                Ok(Emitted {
                    words: Hypothesis::new(text),
                    joins_previous: false,
                })
            }
        }

        let server = Fixture::with_model(
            "whisper",
            Some(Stream::Native),
            Box::new(Interrupted),
            Arc::new(Observed::default()),
        )
        .await;
        let client = server.paired_client().await;
        let (mut recording, mut writer) = Recording::open();
        writer.push(&[0.5; 320]);
        let task = tokio::task::spawn_blocking(move || {
            let transcription = Transcription::<_, Streaming>::delegated(client.recognizer());
            let mut operation = transcription.start(&Language::Automatic).unwrap();
            let prefix = operation.next_finalized(&mut recording).unwrap().unwrap();
            assert_eq!(prefix.as_str(), "stable");
            let Err(error) = operation.next_finalized(&mut recording) else {
                panic!("expected unresolved speech after the prefix")
            };
            assert!(error.unresolved().unwrap().review().is_none());
            assert!(operation.completed().is_none());
            assert!(!recording.reached_end());
        });
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        writer.finish();
        server.stop().await;
    }

    #[tokio::test]
    async fn saved_native_audio_drains_bursts_after_a_slow_consumer() {
        let server = Fixture::start().await;
        let client = server.paired_client().await;
        let task = tokio::task::spawn_blocking(move || {
            let remote = client.recognizer();
            let transcription = Transcription::<_, Streaming>::delegated(remote);
            let mut recording = RecordingReader::from_samples(&[0.5; 32_000]);
            let mut operation = transcription.start(&Language::Automatic).unwrap();
            assert!(operation.next_finalized(&mut recording).unwrap().is_some());
            std::thread::sleep(Duration::from_millis(150));
            let transcript = operation.finish(&mut recording).unwrap();
            assert_eq!(transcript.as_str().split_whitespace().count(), 402);
        });
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.observed.native.load(Ordering::SeqCst), 1);
        server.stop().await;
    }

    struct Agreement;

    impl Recognizer for Agreement {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            Ok(Hypothesis::with_words(
                "hello world",
                vec![
                    TimedWord {
                        start: 0.0,
                        end: 0.01,
                    },
                    TimedWord {
                        start: 0.01,
                        end: 0.02,
                    },
                ],
            ))
        }
    }

    #[tokio::test]
    async fn normal_streaming_dictation_previews_delivers_and_keeps_history() {
        use aria_kit::audio::{ReplayPace, WavReplayCapture, fixture_of};
        use aria_platform::delivery::OutputMode;
        use aria_settings::DeliveryMode;
        use aria_voice::dictation::testing::{CallLog, Loud, settings};
        use aria_voice::dictation::{
            DictationEvent, DictationEventEmitter, DictationPipeline, DictationStage,
            ExecutionControl,
        };

        let server = Fixture::with_model(
            "whisper",
            Some(Stream::Agreement {
                cadence: Cadence::from_millis(100, 1000),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            }),
            Box::new(Agreement),
            Arc::new(Observed::default()),
        )
        .await;
        let client = server.paired_client().await;
        let audio = tempfile::tempdir().unwrap();
        let fixture = fixture_of(audio.path(), 32_000);
        let capture =
            WavReplayCapture::new(Duration::from_secs(5), &fixture, ReplayPace::Realtime).unwrap();
        let log = CallLog::default();
        let delivered = log.clone();
        let control = ExecutionControl::for_test();
        let running = Arc::clone(&control);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::task::spawn_blocking(move || {
            let remote = client.recognizer();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::<_, Streaming>::delegated(remote),
                (log.history(), log.cursor()),
            )
            .hearing_speech(Some(Loud));
            let events = DictationEventEmitter::forwarded_by(move |event| {
                if matches!(
                    &event,
                    DictationEvent::Ghost(_)
                        | DictationEvent::Stage(DictationStage::SegmentDelivered)
                ) {
                    let _ = sender.send(event);
                }
            });
            pipeline
                .execute(
                    settings(DeliveryMode::Streaming, OutputMode::Insert),
                    aria_voice::dictation::PressAudio::Captured,
                    &running,
                    &events,
                    &mut aria_voice::dictation::FixedNames(std::sync::Arc::default()),
                )
                .unwrap()
        });
        let mut previewed = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match events.recv().await.unwrap() {
                    DictationEvent::Ghost(ghost) if ghost.text.as_ref() == "hello world" => {
                        previewed = true;
                    }
                    DictationEvent::Stage(DictationStage::SegmentDelivered) => break,
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(previewed);
        assert!(
            delivered
                .entries()
                .contains(&"deliver:hello world".to_owned())
        );
        assert!(control.request_recording_stop());
        let result = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.result.text, "hello world");
        let entries = delivered.entries();
        assert!(entries.contains(&"engine:whisper".to_owned()));
        assert!(entries.contains(&"completed:hello world".to_owned()));
        server.stop().await;
    }

    struct Capture(std::sync::Mutex<Option<aria_kit::audio::RecordingReader>>);

    impl aria_kit::audio::AudioCapture for Capture {
        fn start(
            &self,
            _: aria_kit::audio::RecordingMode,
            _: aria_kit::audio::Source,
            _: aria_kit::audio::StopSignal,
        ) -> Result<aria_kit::audio::RecordingReader, aria_kit::audio::CaptureError> {
            Ok(self.0.lock().unwrap().take().unwrap())
        }
    }

    fn spawn_dictation(
        remote: RemoteRecognizer,
        recording: RecordingReader,
        delivery: aria_settings::DeliveryMode,
    ) -> (
        tokio::task::JoinHandle<aria_voice::dictation::Executed>,
        aria_voice::dictation::testing::CallLog,
    ) {
        use aria_platform::delivery::OutputMode;
        use aria_voice::dictation::testing::{CallLog, Loud, settings};
        use aria_voice::dictation::{
            DictationEventEmitter, DictationPipeline, ExecutionControl, FixedNames, PressAudio,
        };

        let log = CallLog::default();
        let delivered = log.clone();
        let task = tokio::task::spawn_blocking(move || {
            DictationPipeline::new(
                Capture(std::sync::Mutex::new(Some(recording))),
                Transcription::<_, Streaming>::delegated(remote),
                (log.history(), log.cursor()),
            )
            .hearing_speech(Some(Loud))
            .execute(
                settings(delivery, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
            .unwrap()
        });
        (task, delivered)
    }

    #[tokio::test]
    async fn complete_dictation_uses_the_hosts_full_context_instead_of_disputed_windows() {
        use aria_settings::DeliveryMode;
        use aria_voice::dictation::testing::Hypotheses;

        let full_context = Hypotheses(|audio| {
            if audio.len() < 24_000 {
                return Err(TranscriptionError::incomplete(None));
            }
            Ok(Hypothesis::new("verified reading"))
        });

        let server = Fixture::with_model(
            "whisper",
            Some(Stream::Agreement {
                cadence: Cadence::from_millis(100, 500),
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            }),
            Box::new(full_context),
            Arc::new(Observed::default()),
        )
        .await;
        let client = server.paired_client().await;
        let (recording, mut writer) = Recording::open();
        writer.push(&[0.5; 24_000]);
        writer.finish();
        let (task, delivered) =
            spawn_dictation(client.recognizer(), recording, DeliveryMode::Complete);
        let result = task.await.unwrap();
        assert_eq!(result.result.text, "verified reading");
        assert!(
            delivered
                .entries()
                .contains(&"deliver:verified reading".to_owned())
        );
        server.stop().await;
    }

    #[tokio::test]
    async fn a_whole_only_server_serves_streaming_dictation_under_its_own_engine() {
        use aria_settings::DeliveryMode;

        let server = Fixture::with_model(
            "parakeet",
            None,
            Box::new(Agreement),
            Arc::new(Observed::default()),
        )
        .await;
        let client = server.paired_client().await;
        let (recording, mut writer) = Recording::open();
        writer.push(&[0.5; 1600]);
        writer.finish();
        let (task, delivered) =
            spawn_dictation(client.recognizer(), recording, DeliveryMode::Streaming);
        let result = task.await.unwrap();
        assert_eq!(result.result.text, "hello world");
        let entries = delivered.entries();
        assert!(entries.contains(&"engine:parakeet".to_owned()));
        assert!(entries.contains(&"deliver:hello world".to_owned()));
        server.stop().await;
    }

    #[tokio::test]
    async fn later_speech_does_not_validate_a_delayed_silence_guess() {
        use std::sync::Mutex;

        use aria_kit::transcription::{ChunkStream, Emitted};
        use aria_settings::DeliveryMode;

        struct DecodeGate {
            entered: tokio::sync::Notify,
            release: Mutex<mpsc::Receiver<()>>,
        }
        struct Delayed(Arc<DecodeGate>);
        impl Recognizer for Delayed {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }
            fn recognize_with(
                &self,
                _: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                panic!("the native decoder owns this recording")
            }
            fn open_stream(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
                Ok(Some(Box::new(Decoder {
                    gate: Arc::clone(&self.0),
                    first: true,
                })))
            }
        }
        struct Decoder {
            gate: Arc<DecodeGate>,
            first: bool,
        }
        impl ChunkStream for Decoder {
            fn chunk_samples(&self) -> usize {
                1600
            }
            fn feed(&mut self, audio: &[f32]) -> Result<Emitted, TranscriptionError> {
                let words = if std::mem::take(&mut self.first) {
                    assert!(audio.iter().all(|sample| *sample == 0.0));
                    self.gate.entered.notify_one();
                    self.gate
                        .release
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))
                        .unwrap();
                    Hypothesis::with_words(
                        "Mm-hmm. hello",
                        vec![
                            TimedWord {
                                start: 0.0,
                                end: 0.05,
                            },
                            TimedWord {
                                start: 0.05,
                                end: 0.1,
                            },
                        ],
                    )
                } else {
                    Hypothesis::new("")
                };
                Ok(Emitted {
                    words,
                    joins_previous: false,
                })
            }
        }

        for delivery in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let (release, released) = mpsc::channel();
            let gate = Arc::new(DecodeGate {
                entered: tokio::sync::Notify::new(),
                release: Mutex::new(released),
            });
            let server = Fixture::with_model(
                "whisper",
                Some(Stream::Native),
                Box::new(Delayed(Arc::clone(&gate))),
                Arc::new(Observed::default()),
            )
            .await;
            let client = server.paired_client().await;
            let (recording, mut writer) = Recording::open();
            writer.push(&[0.0; 1600]);
            let (task, delivered) = spawn_dictation(client.recognizer(), recording, delivery);
            tokio::time::timeout(Duration::from_secs(3), gate.entered.notified())
                .await
                .unwrap();
            writer.push(&[0.5; 1600]);
            writer.finish();
            release.send(()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(3), task)
                .await
                .unwrap()
                .unwrap();
            server.stop().await;
            assert_eq!(result.result.text, "hello", "{delivery:?}");
            let text: String = delivered
                .entries()
                .iter()
                .filter_map(|entry| entry.strip_prefix("deliver:"))
                .collect();
            assert_eq!(text, "hello", "{delivery:?}");
            assert!(delivered.entries().contains(&"completed:hello".to_owned()));
        }
    }

    #[tokio::test]
    async fn cancelling_idle_audio_joins_the_remote_worker_without_ending_capture() {
        let server = Fixture::start().await;
        let client = server.paired_client().await;
        let (mut recording, writer) = Recording::open();
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let task = tokio::task::spawn_blocking(move || {
            let remote = client.recognizer();
            let transcription = Transcription::<_, Streaming>::delegated(remote);
            let mut operation = transcription
                .start_with(&Language::Automatic, &worker_cancel)
                .unwrap();
            assert!(matches!(
                operation.next_update(&mut recording),
                Err(TranscriptionError::Cancelled)
            ));
            assert!(recording.ended_at().is_none());
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.observed.native.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .unwrap()
            .unwrap();
        writer.finish();
        server.stop().await;
    }

    /// The two halves of [`ResponseValidator::accept`], as the stream feeds them.
    impl ResponseValidator {
        fn update(
            &mut self,
            update: TranscriptUpdate,
            retained_from: u64,
            decoded_to: u64,
            completed: Option<Completion>,
            sent: u64,
        ) -> Result<Option<Event>, RemoteClientError> {
            let event = Event::Update {
                update,
                retained_from,
                decoded_to,
                words_settled: false,
                completed: completed.map(Box::new),
            };
            Ok(match self.accept(event, sent, false)? {
                Accepted::Forward(event) => Some(event),
                Accepted::Held => None,
                Accepted::Finished(_) => unreachable!("an update never finishes the stream"),
            })
        }

        fn complete(
            &mut self,
            transcript: Completion,
            uploaded: bool,
        ) -> Result<Vec<Event>, RemoteClientError> {
            match self.accept(Event::Complete(transcript), 0, uploaded)? {
                Accepted::Finished(terminal) => Ok(terminal),
                Accepted::Forward(_) | Accepted::Held => unreachable!("Complete ends the stream"),
            }
        }
    }

    fn transcript(text: &str) -> Completion {
        Completion {
            text: text.into(),
            engine: "whisper".into(),
        }
    }

    fn finalized(text: &str, span: std::ops::Range<u64>) -> TranscriptUpdate {
        TranscriptUpdate::Finalized(TranscriptSegment::new(text, Some(span)).unwrap())
    }

    #[test]
    fn a_completed_prefix_cannot_claim_the_rest_has_already_arrived() {
        let mut responses = ResponseValidator::new("whisper");
        let prefix = Event::Update {
            update: finalized("twenty", 0..8),
            retained_from: 0,
            decoded_to: 16,
            words_settled: true,
            completed: Some(Box::new(transcript("twenty one"))),
        };
        assert!(matches!(
            responses.accept(prefix, 16, true),
            Err(RemoteClientError::Response)
        ));
    }

    #[test]
    fn a_completion_claim_holds_the_tail_until_complete() {
        let words = QUEUE_CAPACITY * 3;
        let text = vec!["word"; words].join(" ");
        let mut responses = ResponseValidator::new("whisper");
        for index in 0..words as u64 {
            assert!(
                responses
                    .update(
                        finalized("word", index..index + 1),
                        index,
                        words as u64,
                        Some(transcript(&text)),
                        words as u64,
                    )
                    .unwrap()
                    .is_none()
            );
        }
        let held = &responses.claim.as_ref().unwrap().held;
        assert_eq!(held.len(), words);
        assert!(held.iter().all(|event| matches!(
            event,
            Event::Update {
                completed: None,
                ..
            }
        )));
        let terminal = responses.complete(transcript(&text), true).unwrap();
        assert_eq!(terminal.len(), words + 1);
        assert!(matches!(
            terminal.first(),
            Some(Event::Update {
                completed: Some(_),
                ..
            })
        ));
        assert!(terminal[1..words].iter().all(|event| matches!(
            event,
            Event::Update {
                completed: None,
                ..
            }
        )));
        assert!(matches!(terminal.last(), Some(Event::Complete(_))));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_output_times_out() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        assert!(
            sender
                .try_send(Event::Complete(transcript("first")))
                .is_ok()
        );
        let began = tokio::time::Instant::now();
        assert!(matches!(
            send_event(&sender, Event::Complete(transcript("second"))).await,
            Err(RemoteClientError::Backpressure)
        ));
        assert_eq!(began.elapsed(), OUTPUT_STALL_TIMEOUT);
    }

    #[test]
    fn responses_reject_regressing_undecoded_or_released_positions() {
        let mut responses = ResponseValidator::new("whisper");
        responses
            .update(finalized("hello", 0..10), 5, 10, None, 20)
            .unwrap();
        for (retained_from, decoded_to, span) in [
            (5, 9, 5..9),
            (4, 10, 5..10),
            (5, 10, 4..10),
            (5, 21, 5..20),
            (5, 10, 5..11),
        ] {
            assert!(
                responses
                    .update(
                        finalized("world", span),
                        retained_from,
                        decoded_to,
                        None,
                        20
                    )
                    .is_err()
            );
        }
        assert!(
            responses
                .update(finalized("world", 10..20), 10, 20, None, 20)
                .unwrap()
                .is_some()
        );
        assert!(responses.complete(transcript("hello world"), true).is_ok());
    }

    #[test]
    fn responses_reject_inconsistent_completion_and_oversized_text() {
        let mut responses = ResponseValidator::new("whisper");
        assert!(
            responses
                .update(
                    finalized("hello", 0..10),
                    0,
                    20,
                    Some(transcript("different")),
                    20
                )
                .is_err()
        );
        let mut responses = ResponseValidator::new("whisper");
        responses
            .update(finalized("hello", 0..10), 0, 20, None, 20)
            .unwrap();
        assert!(responses.complete(transcript("hello"), false).is_err());
        let mut responses = ResponseValidator::new("whisper");
        responses
            .update(finalized("hello", 0..10), 0, 20, None, 20)
            .unwrap();
        assert!(responses.complete(transcript("different"), true).is_err());

        let mut responses = ResponseValidator::new("whisper");
        let mut wrong_engine = transcript("hello");
        wrong_engine.engine = "parakeet".into();
        assert!(
            responses
                .update(finalized("hello", 0..10), 0, 20, Some(wrong_engine), 20)
                .is_err()
        );

        let mut responses = ResponseValidator::new("whisper");
        responses
            .update(
                finalized("hello", 0..10),
                0,
                20,
                Some(transcript("hello")),
                20,
            )
            .unwrap();
        assert!(matches!(
            responses.update(
                TranscriptUpdate::Provisional {
                    text: String::new(),
                    source_window: None
                },
                0,
                20,
                None,
                20
            ),
            Err(RemoteClientError::Response)
        ));

        let mut responses = ResponseValidator::new("whisper");
        let maximum = "x".repeat(MAX_TEXT_BYTES);
        responses
            .update(finalized(&maximum, 0..10), 0, 20, None, 20)
            .unwrap();
        assert!(
            responses
                .update(finalized("more", 10..20), 0, 20, None, 20)
                .is_err()
        );
    }

    #[test]
    fn only_incomplete_preserves_the_queued_finalized_prefix() {
        let queued = |error| {
            let (sender, events) = mpsc::sync_channel(3);
            let (finished, result) = mpsc::sync_channel(1);
            for update in [
                finalized("first", 0..1),
                TranscriptUpdate::Provisional {
                    text: "disputed".into(),
                    source_window: None,
                },
                finalized("second", 1..2),
            ] {
                assert!(
                    sender
                        .try_send(Event::Update {
                            update,
                            retained_from: 0,
                            decoded_to: 2,
                            words_settled: false,
                            completed: None,
                        })
                        .is_ok()
                );
            }
            finished.send(Err(error)).unwrap();
            Session {
                events,
                result,
                after_prefix: None,
                stop: CancelToken::new(),
            }
        };
        let cancel = CancelToken::never();
        let mut session = queued(RemoteClientError::Rpc(
            RpcErrorCode::TranscriptionIncomplete,
        ));
        for expected in ["first", "second"] {
            assert!(matches!(
                session.next(&cancel),
                Ok(Event::Update {
                    update: TranscriptUpdate::Finalized(segment),
                    ..
                }) if segment.as_str() == expected
            ));
        }
        assert!(matches!(
            session.next(&cancel),
            Err(RemoteClientError::Rpc(
                RpcErrorCode::TranscriptionIncomplete
            ))
        ));
        assert!(matches!(
            queued(RemoteClientError::Cancelled).next(&cancel),
            Err(RemoteClientError::Cancelled)
        ));
    }

    #[test]
    fn a_disconnected_session_preserves_its_worker_error() {
        let (sender, events) = mpsc::sync_channel(1);
        let (finished, result) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            finished
                .send(Err(RemoteClientError::Identity(identity::Error::Unpaired)))
                .unwrap();
            drop(sender);
        });
        let mut session = Session {
            events,
            result,
            after_prefix: None,
            stop: CancelToken::new(),
        };
        assert!(matches!(
            session.next(&CancelToken::never()),
            Err(RemoteClientError::Identity(_))
        ));
        drop(session);
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn own_voice_rejection_precedes_upload_and_corrections_stay_on_device() {
        use aria_kit::speaker::{Diarizer, Embedder, LevelSegmenter, SpeakerError};
        use aria_kit::transcription::layer::vocabulary::{PersonalRules, VocabularyMatcher};
        use aria_voice::dictation::{DictationPipeline, testing::Loud};
        use aria_voice::stt::Transcription;

        struct Voice([f32; 2]);
        impl Embedder for Voice {
            fn embed(&mut self, _: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
                Ok(Some(self.0.to_vec()))
            }
            fn dimension(&self) -> usize {
                2
            }
        }

        let server = super::super::host::tests::Fixture::start().await;
        let client = server.paired_client().await;
        let observed = std::sync::Arc::clone(&server.observed);
        tokio::task::spawn_blocking(move || {
            let samples = vec![0.25; 64_000];
            let matcher = VocabularyMatcher::compile(
                &[],
                PersonalRules::new(
                    vec![],
                    vec![("raw model words".into(), "ProjectOnly".into())],
                ),
            )
            .unwrap();
            for (voice, accepted) in [([0.0, 1.0], false), ([1.0, 0.0], true)] {
                let enrolled = vec![aria_kit::speaker::enrolled_voice(
                    "owner",
                    aria_voice::speaker::Role::Owner,
                    vec![1.0, 0.0],
                )];
                let diarizer = Diarizer::new(Voice(voice), enrolled);
                let remote = client.recognizer();
                let pipeline =
                    DictationPipeline::new((), Transcription::<_, Whole>::delegated(remote), ())
                        .hearing_speech(Some(Loud))
                        .tracking_voices(Some(diarizer), Some(LevelSegmenter))
                        .rewriting(aria_voice::dictation::Rewrites::new());
                let mut recording = aria_kit::audio::RecordingReader::from_samples(&samples);
                let result = pipeline.transcribe(
                    &mut recording,
                    &Language::Automatic,
                    true,
                    Some(&matcher),
                    &matcher.favored(),
                    &aria_voice::dictation::Cleanup {
                        enabled: true,
                        fillers: true,
                        backtrack: false,
                        llm: true,
                        target: None,
                    },
                    "test",
                    &CancelToken::never(),
                );
                if accepted {
                    assert_eq!(result.unwrap().transcript.as_str(), "ProjectOnly");
                    assert_eq!(
                        observed.samples.lock().unwrap().as_slice(),
                        std::slice::from_ref(&samples)
                    );
                } else {
                    assert!(matches!(
                        result,
                        Err(aria_voice::dictation::DictationError::NoSpeech)
                    ));
                    assert!(observed.samples.lock().unwrap().is_empty());
                }
            }
        })
        .await
        .unwrap();
        server.stop().await;
    }

    #[tokio::test]
    async fn a_closed_upload_leaves_the_verdict_to_the_response_without_claiming_stop() {
        for accepted in 0..=2 {
            let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
            let progress = UploadProgress::default();
            let uploading = upload(
                Start {
                    engine: "whisper".into(),
                    language: Language::Automatic,
                    strategy: Strategy::Streaming,
                    accepts_inferred_sources: true,
                },
                RecordingReader::from_samples(&[0.5]),
                sender,
                &progress,
            );
            let closing = async move {
                for _ in 0..accepted {
                    receiver.recv().await.unwrap();
                }
            };
            let ((), result) = tokio::join!(biased; closing, uploading);
            result.unwrap();
            assert_eq!(
                progress.sent.load(Ordering::Acquire),
                u64::from(accepted == 2)
            );
            assert!(!progress.finished.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn upload_preserves_pcm_and_explicit_completion_with_bounded_chunks() {
        let samples: Vec<_> = (0..AUDIO_CHUNK_SAMPLES + 1)
            .map(|index| if index % 2 == 0 { 0.5 } else { -0.5 })
            .collect();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        let progress = UploadProgress::default();
        let uploading = upload(
            Start {
                engine: "test".into(),
                language: Language::Automatic,
                strategy: Strategy::Streaming,
                accepts_inferred_sources: true,
            },
            RecordingReader::from_samples(&samples),
            sender,
            &progress,
        );
        let collecting = async {
            let mut messages = Vec::new();
            while let Some(message) = receiver.recv().await {
                messages.push(message);
            }
            messages
        };
        let (result, messages) = tokio::join!(uploading, collecting);
        result.unwrap();
        assert!(progress.finished.load(Ordering::Acquire));
        assert_eq!(progress.sent.load(Ordering::Acquire), samples.len() as u64);
        assert_eq!(messages.len(), 4);
        let Some(wire::inference_request::Body::Start(start)) = &messages[0].body else {
            panic!("opening start");
        };
        assert_eq!(start.strategy, i32::from(Strategy::Streaming));
        let chunks: Vec<_> = messages[1..3]
            .iter()
            .flat_map(|message| {
                let Some(wire::inference_request::Body::Audio(bytes)) = &message.body else {
                    panic!("audio chunk");
                };
                assert!(bytes.len() as u64 <= AUDIO_CHUNK_SAMPLES * 2);
                bytes
                    .chunks_exact(2)
                    .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            })
            .collect();
        assert_eq!(
            chunks,
            samples
                .iter()
                .map(|sample| pcm16_from_f32(*sample))
                .collect::<Vec<_>>()
        );
        assert!(matches!(
            messages.last().unwrap().body,
            Some(wire::inference_request::Body::Stop(_))
        ));
    }

    #[test]
    fn cancellation_and_deadline_stop_a_stalled_remote_request() {
        let cancel = CancelToken::new();
        run(async {
            let request = bounded(
                &cancel,
                OVERALL_TIMEOUT,
                std::future::pending::<Result<(), RemoteClientError>>(),
            );
            let trigger = async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                cancel.cancel();
            };
            let (result, ()) = tokio::join!(request, trigger);
            assert!(matches!(result, Err(RemoteClientError::Cancelled)));
            let result = bounded(
                &CancelToken::never(),
                Duration::from_millis(1),
                std::future::pending::<Result<(), RemoteClientError>>(),
            )
            .await;
            assert!(matches!(result, Err(RemoteClientError::Timeout)));
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unresolved_speech_crosses_the_wire_without_the_disputed_words() {
        use crate::daemon::inference::engine::recognition_failure;
        use aria_kit::transcription::layer;

        let review = TranscriptSegment::new("private words", Some(10..20)).unwrap();
        let failure = recognition_failure(TranscriptionError::incomplete(Some(review)));
        assert!(!failure.message.contains("private words"));
        let mut ordinary =
            recognition_failure(TranscriptionError::Processing(layer::Error::TooLarge));
        ordinary.message.clone_from(&failure.message);

        let received = recognition_error(rpc_error(protocol::failure_status(failure)));
        assert!(received.unresolved().unwrap().review().is_none());
        assert!(!received.was_deferred_to_end());
        assert!(matches!(
            recognition_error(rpc_error(protocol::failure_status(ordinary))),
            TranscriptionError::Inference { .. }
        ));
    }

    #[test]
    fn remote_errors_do_not_repeat_untrusted_messages() {
        let status: tonic::Status = crate::ipc::protocol::failure_status(
            aria_settings::rpc::RpcFailure::new(RpcErrorCode::Internal, "private transcript"),
        );
        let error = rpc_error(status);
        assert_eq!(error.to_string(), "remote operation failed (internal)");
        assert!(!format!("{error:?}").contains("private transcript"));
    }

    #[test]
    fn an_unconfirmed_pin_does_not_claim_the_servers_verdict() {
        let error = identity_error(identity::Error::DurabilityUnconfirmed(
            DocumentError::NoParentDirectory,
        ));
        assert!(matches!(error, RemoteClientError::PinUnconfirmed(_)));
        assert!(!aria_primitives::error_chain(&error).contains("authorization"));
    }

    #[test]
    fn an_unpaired_home_builds_nothing_and_creates_no_credentials() {
        let home = tempfile::tempdir().unwrap();
        assert!(matches!(
            RemoteRecognizer::open_pinned(home.path()),
            Err(RemoteClientError::Identity(_))
        ));
        assert!(!home.path().join(".aria/inference/client.json").exists());
    }

    #[test]
    fn keepalive_constants_bound_dead_links_within_server_keepalive() {
        assert!(tls::KEEPALIVE_TIMEOUT < tls::KEEPALIVE_INTERVAL);
        assert!(
            tls::KEEPALIVE_INTERVAL + tls::KEEPALIVE_TIMEOUT
                <= crate::daemon::server::lan::LAN_KEEPALIVE_INTERVAL
        );
    }

    struct BlackholeProxy {
        endpoint: aria_settings::config::ServerEndpoint,
        drop_active: tokio::sync::watch::Sender<u64>,
        closed_rx: tokio::sync::watch::Receiver<u64>,
        connections: Arc<AtomicU64>,
        task: tokio::task::JoinHandle<()>,
    }

    impl BlackholeProxy {
        async fn start(upstream: &aria_settings::config::ServerEndpoint) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            use tokio::net::{TcpListener, TcpStream};

            let upstream_addr = upstream
                .to_string()
                .strip_prefix("https://")
                .expect("https server endpoint")
                .to_owned();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = aria_settings::config::ServerEndpoint::parse(&format!(
                "https://{}",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let (drop_active, drop_rx) = tokio::sync::watch::channel(0u64);
            let (closed_tx, closed_rx) = tokio::sync::watch::channel(0u64);
            let connections = Arc::new(AtomicU64::new(0));
            let count = Arc::clone(&connections);
            let task = tokio::spawn(async move {
                while let Ok((client, _)) = listener.accept().await {
                    let generation = count.fetch_add(1, Ordering::SeqCst) + 1;
                    let Ok(server) = TcpStream::connect(&upstream_addr).await else {
                        continue;
                    };
                    let mut rx = drop_rx.clone();
                    let closed = closed_tx.clone();
                    tokio::spawn(async move {
                        let (mut cr, mut cw) = client.into_split();
                        let (mut sr, mut sw) = server.into_split();
                        let mut rx_a = rx.clone();
                        let c2s = async {
                            let mut buf = [0u8; 4096];
                            loop {
                                tokio::select! {
                                    biased;
                                    Ok(()) = rx_a.changed() => {
                                        if *rx_a.borrow() >= generation {
                                            // Drain client bytes silently without closing the socket.
                                            while cr.read(&mut buf).await.unwrap_or(0) > 0 {}
                                            let _ = closed.send_if_modified(|last| {
                                                if *last < generation {
                                                    *last = generation;
                                                    true
                                                } else {
                                                    false
                                                }
                                            });
                                            break;
                                        }
                                    }
                                    read = cr.read(&mut buf) => {
                                        match read {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                if sw.write_all(&buf[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        let s2c = async {
                            let mut buf = [0u8; 4096];
                            loop {
                                tokio::select! {
                                    biased;
                                    Ok(()) = rx.changed() => {
                                        if *rx.borrow() >= generation {
                                            std::future::pending::<()>().await;
                                        }
                                    }
                                    read = sr.read(&mut buf) => {
                                        match read {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                if cw.write_all(&buf[..n]).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        };
                        tokio::select! {
                            () = c2s => {}
                            () = s2c => {}
                        }
                    });
                }
            });
            Self {
                endpoint,
                drop_active,
                closed_rx,
                connections,
                task,
            }
        }

        fn blackhole_existing(&self) -> u64 {
            let current = self.connections.load(Ordering::SeqCst);
            let _ = self.drop_active.send(current);
            current
        }

        async fn wait_closed(&mut self, generation: u64) {
            tokio::time::timeout(
                Duration::from_secs(3),
                self.closed_rx.wait_for(|closed| *closed >= generation),
            )
            .await
            .expect("idle keepalive should close the blackholed connection")
            .unwrap();
        }

        fn stop(self) {
            self.task.abort();
        }
    }

    #[tokio::test]
    async fn presses_after_a_silent_drop_reconnect_to_a_live_server() {
        let server = Fixture::start().await;
        let mut proxy = BlackholeProxy::start(server.endpoint()).await;
        let home = tempfile::tempdir().unwrap();
        server
            .pair_via(home.path().to_owned(), proxy.endpoint.clone())
            .await;

        let recognizer = RemoteRecognizer::open_with_keepalive(
            home.path(),
            Duration::from_millis(80),
            Duration::from_millis(80),
        )
        .unwrap();

        let first = recognizer.clone();
        let text = tokio::task::spawn_blocking(move || {
            first
                .recognize_with(&[0.5; 320], &Language::Automatic, &CancelToken::never())
                .unwrap()
                .into_text()
        })
        .await
        .unwrap();
        assert_eq!(text, "raw model words");

        let blackholed = proxy.blackhole_existing();
        proxy.wait_closed(blackholed).await;

        let second = recognizer.clone();
        let started = std::time::Instant::now();
        let text = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || {
                second
                    .recognize_with(&[0.5; 320], &Language::Automatic, &CancelToken::never())
                    .unwrap()
                    .into_text()
            }),
        )
        .await
        .expect("reconnected well before ADMIN_TIMEOUT")
        .unwrap();
        assert_eq!(text, "raw model words");
        assert!(started.elapsed() < Duration::from_secs(3));

        proxy.stop();
        server.stop().await;
    }

    #[tokio::test]
    async fn a_press_ends_when_its_link_dies_midway() {
        let server = Fixture::start().await;
        let proxy = BlackholeProxy::start(server.endpoint()).await;
        let home = tempfile::tempdir().unwrap();
        server
            .pair_via(home.path().to_owned(), proxy.endpoint.clone())
            .await;

        let recognizer = RemoteRecognizer::open_with_keepalive(
            home.path(),
            Duration::from_millis(80),
            Duration::from_millis(80),
        )
        .unwrap();

        let (mut recording, mut writer) = Recording::open();
        writer.push(&[0.5; 320]);
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task = tokio::task::spawn_blocking(move || {
            let transcription = Transcription::<_, Streaming>::delegated(recognizer);
            let mut operation = transcription.start(&Language::Automatic).unwrap();
            let first = operation.next_finalized(&mut recording).unwrap();
            assert!(first.is_some());
            let _ = started_tx.send(());
            operation.finish(&mut recording)
        });

        tokio::time::timeout(Duration::from_secs(3), started_rx)
            .await
            .unwrap()
            .unwrap();
        proxy.blackhole_existing();

        let outcome = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("mid-stream silent drop fails promptly via HTTP/2 keepalive")
            .unwrap();
        assert!(outcome.is_err());

        writer.finish();
        proxy.stop();
        server.stop().await;
    }
}
