//! Receives LAN audio and dictates it through the press pipeline.
//! [`crate::daemon::relay`] validates the stream and forwards its audio to
//! the press. [`push`] feeds the same session one request at a time.

mod push;

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use aria_kit::audio::{FeedEnd, PushedFeed};
use aria_kit::cancel::CancelToken;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use crate::ipc::wire;
use aria_assistant::chat::DeliverCall;
use aria_platform::delivery::{DeliveryError, DeliveryOutcome, OutputMode, ReturnIntent};
use aria_settings::ApplicationId;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::dictation::{Delivered, DictationError, DictationSettings, ReturnOffer};
use aria_voice::microphone::Gate;

use super::super::capture::FEED_CHUNKS;
use super::super::chat::ChatHandle;
use super::super::dictation::{DictationRuntime, DictationRuntimeError, RelaySettings};
use super::super::relay::{
    self, Opened, Opening, PhoneText, Phones, PushEnd, RecordingId, RelayError, RelayStage, Reply,
    ReplyChannel, TypedPhoneText,
};
use super::super::server::lan::MAX_LAN_STREAMS;

use push::{EndedRecordings, PushRecording, Retained};

const METHOD: &str = "RelayService/Relay";
const DELIVER_METHOD: &str = "RelayService/Deliver";
const PUSH_METHOD: &str = "RelayService/Push";

/// Room for every event one session emits, so the worker never waits on a
/// client that is slow to read.
const EVENT_CAPACITY: usize = 8;

/// Served only by persistent daemons with relay enabled.
pub(in crate::daemon) struct RelayRpc {
    dictation: Arc<DictationRuntime>,
    /// Phone text takes turns with replies and prompt runs.
    chat: ChatHandle,
    microphone: Arc<Gate>,
    /// The daemon's stop, so a session in flight ends with it rather than
    /// holding the drain open until one of its own clocks runs out.
    shutdown: CancellationToken,
    phones: Arc<Phones>,
    named_recordings: Arc<NamedRecordings<Streaming<wire::RelayRequest>>>,
}

impl RelayRpc {
    pub(in crate::daemon) fn new(
        dictation: Arc<DictationRuntime>,
        chat: ChatHandle,
        microphone: Arc<Gate>,
        phones: Arc<Phones>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            dictation,
            chat,
            microphone,
            shutdown,
            phones,
            named_recordings: Arc::default(),
        }
    }

    /// The settings a relay reads at admission, and what its Return may do.
    fn session_settings(
        &self,
        method: &'static str,
    ) -> Result<(DictationSettings, ReturnPolicy), Status> {
        let RelaySettings {
            dictation: mut settings,
            phone_submits,
        } = self
            .dictation
            .relay_settings()
            .map_err(|error| relay::redacted(super::failed(method, &error)))?;
        let return_policy = ReturnPolicy::new(phone_submits, settings.output_mode);
        settings.output_mode = return_policy.output_mode(settings.output_mode);
        if settings.application_excluded() {
            return Err(relay::redacted(super::failed(
                method,
                &DictationError::ApplicationExcluded,
            )));
        }
        Ok((settings, return_policy))
    }

    /// A phone revoked since the call was admitted records nothing.
    fn revocation(&self, phone: Option<&[u8; 32]>) -> Result<CancellationToken, Status> {
        match phone {
            Some(phone) => self.phones.connection(phone).ok_or_else(relay::unpaired),
            None => Ok(CancellationToken::new()),
        }
    }

    async fn type_phone_text(&self, phone_text: PhoneText) -> Result<TypedPhoneText, Status> {
        let RelaySettings {
            dictation: settings,
            phone_submits,
        } = self
            .dictation
            .relay_settings()
            .map_err(|error| relay::redacted(super::failed(DELIVER_METHOD, &error)))?;
        if settings.application_excluded() {
            return Err(relay::redacted(super::failed(
                DELIVER_METHOD,
                &DictationError::ApplicationExcluded,
            )));
        }
        // Typed, a line break acts as Return. The phone picks this text,
        // unlike a recording's, so it holds one only where it may press
        // Return.
        if !phone_submits && aria_platform::delivery::holds_line_break(&phone_text.text) {
            return Err(relay::redacted(super::failed(
                DELIVER_METHOD,
                RpcFailure::new(
                    RpcErrorCode::InvalidRequest,
                    "the text holds a key the phone may not press",
                ),
            )));
        }
        let output_mode = phone_text_mode(phone_submits, settings.output_mode, phone_text.submit);
        let _claim = self
            .microphone
            .admit_phone_text()
            .ok_or_else(|| relay::redacted(super::failed(DELIVER_METHOD, &DictationError::Busy)))?;
        let application = settings.application;
        let call = DeliverCall {
            text: phone_text.text,
            // Pinned to the app checked above. A bundle ID that isn't a valid
            // application ID pins nothing.
            application: application
                .as_ref()
                .and_then(|application| application.bundle_id.clone())
                .and_then(|id| ApplicationId::new(id).ok()),
            output_mode,
        };
        let delivery = self
            .chat
            .deliver(call)
            .await
            .map_err(|error| relay::redacted(super::failed(DELIVER_METHOD, &error)))?;
        super::served(DELIVER_METHOD);
        Ok(TypedPhoneText {
            delivery,
            // Submission presses Return after inserted text, or fails.
            submitted: output_mode == OutputMode::InsertAndSubmit
                && delivery == DeliveryOutcome::Inserted,
            application_name: match delivery {
                DeliveryOutcome::Inserted => application.map(|application| application.name),
                DeliveryOutcome::Copied => None,
            },
        })
    }
}

/// Asking for Return gives up insert-or-copy's clipboard fallback, since
/// Return needs a field.
fn phone_text_mode(permitted: bool, chosen: OutputMode, submit: bool) -> OutputMode {
    match (permitted, chosen) {
        (false, OutputMode::InsertAndSubmit) => OutputMode::Insert,
        (true, OutputMode::Insert | OutputMode::InsertOrCopy) if submit => {
            OutputMode::InsertAndSubmit
        }
        _ => chosen,
    }
}

type EventStream = Pin<Box<dyn Stream<Item = Result<wire::RelayEvent, Status>> + Send>>;
type Events = mpsc::Sender<Result<wire::RelayEvent, Status>>;

#[tonic::async_trait]
impl wire::relay_service_server::RelayService for RelayRpc {
    type RelayStream = EventStream;

    async fn deliver(
        &self,
        request: Request<wire::RelayDeliverRequest>,
    ) -> Result<Response<wire::RelayDeliverResponse>, Status> {
        let phone_text = PhoneText::try_from(request.into_inner())
            .map_err(|error| relay::redacted(super::invalid_request(DELIVER_METHOD, &error)))?;
        Ok(Response::new(
            self.type_phone_text(phone_text).await?.into(),
        ))
    }

    async fn push(
        &self,
        request: Request<wire::RelayPushRequest>,
    ) -> Result<Response<wire::RelayPushResponse>, Status> {
        let device = relay::presented(&request);
        let events = self.take_push(device, request.into_inner()).await?;
        Ok(Response::new(wire::RelayPushResponse { events }))
    }

    async fn relay(
        &self,
        request: Request<Streaming<wire::RelayRequest>>,
    ) -> Result<Response<Self::RelayStream>, Status> {
        let phone = relay::presented(&request);
        let mut requests = request.into_inner();

        // Before the stream opens, so a client that opened badly learns it
        // from the call rather than from an event it has to interpret.
        let opened = relay::open(&mut requests)
            .await
            .map_err(|error| relay::redacted(super::failed(METHOD, &error)))?;
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        match opened {
            Opened::Continued(recording) => {
                self.named_recordings
                    .resume(&(phone, recording), requests, events)
                    .await
                    .map_err(|error| relay::redacted(super::failed(METHOD, &error)))?;
            }
            Opened::Started(opening, recording) => {
                let (settings, return_policy) = self.session_settings(METHOD)?;
                let revoked = self.revocation(phone.as_ref())?;
                let (client, continuations) = match recording {
                    Some(recording) => {
                        let client = Client::continuable(events, revoked, self.shutdown.clone());
                        let continuations = self
                            .named_recordings
                            .open((phone, recording), client.settled.clone())
                            .map_err(|error| relay::redacted(super::failed(METHOD, &error)))?;
                        (client, Some(continuations))
                    }
                    None => (Client::new(events, revoked, self.shutdown.clone()), None),
                };
                let session = Session {
                    client,
                    microphone: Arc::clone(&self.microphone),
                    dictation: Arc::clone(&self.dictation),
                    opening,
                    return_policy,
                    settings,
                    continuations,
                };
                // The session's press claims the recorder once the first
                // audio arrives.
                tokio::spawn(session.run(requests));
            }
        }
        Ok(Response::new(Box::pin(ReceiverStream::new(receiver))))
    }
}

/// What the session tells the relay client, and whether a client still
/// hears it. The daemon stopping cancels the session, and so does revoking
/// its phone.
struct Client {
    method: &'static str,
    listener: Arc<Mutex<Listener>>,
    /// Fires once no stream can take over the recording.
    settled: CancellationToken,
    push_cancel: CancellationToken,
    revoked: CancellationToken,
    shutdown: CancellationToken,
}

enum Listener {
    /// The stream of a recording its client didn't name. No stream continues
    /// it, so no `RelayCancel` could reach it once this one is gone: its
    /// client not reading cancels it.
    Only(Events),
    /// A named recording's stream no other takes over from. Once its client
    /// stops reading, no Return follows the text.
    Last(Events),
    /// The stream that started a named recording the Mac still takes audio
    /// for, which another can take over from. Its client not reading ends
    /// nothing: it may come back.
    Replaceable(Events),
    /// A stream that took over such a recording, which another can take
    /// over from in turn. It opened with CONTINUED, so it hears no
    /// RECORDING.
    Continuing(Events),
    /// A named recording's stream failed, and no other continues it yet.
    Away,
    /// The stream failed, and none continues the recording any more.
    Gone,
}

/// The phone that started a recording, by its certificate, and the name it
/// gave the recording. Only that phone continues it.
type Named = (Option<[u8; 32]>, RecordingId);

/// A device's named recordings: those a stream can continue, and those
/// `Push` requests feed. One name, and one bound, covers both while they
/// are under way.
struct NamedRecordings<S>(Mutex<Recordings<S>>);

struct Recordings<S> {
    held: HashMap<Named, Held<S>>,
    /// Pushed recordings that ended. Their names stay taken, outside
    /// the bound.
    ended: EndedRecordings,
}

enum Held<S> {
    Streamed(Offered<S>),
    Pushed(Arc<PushRecording>),
}

enum PushAdmission {
    New,
    Existing(Arc<PushRecording>),
}

impl<S> Recordings<S> {
    fn pushed(&mut self, named: &Named) -> Result<Option<Arc<PushRecording>>, RelayError> {
        match self.held.get(named) {
            Some(Held::Pushed(recording)) => Ok(Some(Arc::clone(recording))),
            Some(Held::Streamed(_)) => Err(RelayError::RecordingIdInUse),
            None => match self.ended.get(named) {
                Some(Retained::Finished(recording)) => Ok(Some(Arc::clone(recording))),
                Some(Retained::Cancelled) => Err(RelayError::RecordingOver),
                None => Ok(None),
            },
        }
    }
}

struct Offered<S> {
    streams: mpsc::Sender<Continuation<S>>,
    /// Fires once the recording takes no more streams.
    settled: CancellationToken,
}

impl<S> Clone for Offered<S> {
    fn clone(&self) -> Self {
        Self {
            streams: self.streams.clone(),
            settled: self.settled.clone(),
        }
    }
}

impl<S> Default for NamedRecordings<S> {
    fn default() -> Self {
        Self(Mutex::new(Recordings {
            held: HashMap::new(),
            ended: EndedRecordings::default(),
        }))
    }
}

struct Continuation<S> {
    requests: S,
    events: Events,
    /// Hears that the recording took the stream.
    taken: oneshot::Sender<()>,
}

impl<S> NamedRecordings<S> {
    /// Lets streams ask to continue `named` until `settled` fires. The name
    /// stays taken until the returned value drops.
    fn open(
        self: &Arc<Self>,
        named: Named,
        settled: CancellationToken,
    ) -> Result<Continuations<S>, RelayError> {
        // One at a time: the session answers each before it reads the next.
        let (sender, streams) = mpsc::channel(1);
        let mut recordings = self.recordings();
        if recordings.held.contains_key(&named) || recordings.ended.get(&named).is_some() {
            return Err(RelayError::RecordingIdInUse);
        }
        check_room(&recordings.held, &named)?;
        let offered = Offered {
            streams: sender,
            settled,
        };
        recordings
            .held
            .insert(named.clone(), Held::Streamed(offered));
        Ok(Continuations {
            named_recordings: Arc::clone(self),
            named,
            streams,
        })
    }

    /// Hands a stream to the recording `named`, and returns once it took it.
    /// A recording that takes no more streams refuses it at once.
    async fn resume(&self, named: &Named, requests: S, events: Events) -> Result<(), RelayError> {
        let recording = match self.recordings().held.get(named) {
            Some(Held::Streamed(offered)) => offered.clone(),
            Some(Held::Pushed(_)) | None => return Err(RelayError::RecordingOver),
        };
        let (taken, answer) = oneshot::channel();
        let continuation = Continuation {
            requests,
            events,
            taken,
        };
        let taking = async {
            recording
                .streams
                .send(continuation)
                .await
                .map_err(|_over| RelayError::RecordingOver)?;
            answer.await.map_err(|_over| RelayError::RecordingOver)
        };
        tokio::select! {
            // The answer first: a stream the recording took just before it
            // settled is its stream.
            biased;
            taken = taking => taken,
            () = recording.settled.cancelled() => Err(RelayError::RecordingOver),
        }
    }

    fn pushed(
        self: &Arc<Self>,
        named: &Named,
        action: wire::RelayPushAction,
    ) -> Result<Option<Arc<PushRecording>>, RelayError>
    where
        S: Send + 'static,
    {
        let mut recordings = self.recordings();
        let recording = recordings.pushed(named)?;
        // CANCEL can overtake request zero. Reserve its name under the
        // same lock that admits a recording, without starting a session.
        if recording.is_none() && action == wire::RelayPushAction::Cancel {
            recordings
                .ended
                .keep(self, named.clone(), Retained::Cancelled);
            return Err(RelayError::RecordingOver);
        }
        Ok(recording)
    }

    fn hold_pushed(
        &self,
        named: Named,
        recording: &Arc<PushRecording>,
    ) -> Result<PushAdmission, RelayError> {
        let mut recordings = self.recordings();
        if let Some(first) = recordings.pushed(&named)? {
            return Ok(PushAdmission::Existing(first));
        }
        check_room(&recordings.held, &named)?;
        recordings
            .held
            .insert(named, Held::Pushed(Arc::clone(recording)));
        Ok(PushAdmission::New)
    }

    fn keep_over(self: &Arc<Self>, named: Named)
    where
        S: Send + 'static,
    {
        let mut recordings = self.recordings();
        if let Some(Held::Pushed(recording)) = recordings.held.remove(&named) {
            recordings
                .ended
                .keep(self, named, Retained::Finished(recording));
        }
    }

    fn forget(&self, named: &Named) {
        self.recordings().held.remove(named);
    }

    fn recordings(&self) -> std::sync::MutexGuard<'_, Recordings<S>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A stream that failed frees its place on the connection while its
/// recording still waits here, and a pushed recording holds none between
/// requests, so the connection's cap doesn't bound them.
fn check_room<S>(recordings: &HashMap<Named, Held<S>>, named: &Named) -> Result<(), RelayError> {
    let held = recordings.keys().filter(|(phone, _)| *phone == named.0);
    if held.count() >= MAX_LAN_STREAMS {
        return Err(RelayError::TooManyRecordings);
    }
    Ok(())
}

struct Continuations<S> {
    named_recordings: Arc<NamedRecordings<S>>,
    named: Named,
    streams: mpsc::Receiver<Continuation<S>>,
}

impl<S> Continuations<S> {
    async fn next(&mut self) -> Continuation<S> {
        match self.streams.recv().await {
            Some(continuation) => continuation,
            // `named_recordings` holds a sender until this drops.
            None => std::future::pending().await,
        }
    }
}

impl<S> Drop for Continuations<S> {
    fn drop(&mut self) {
        self.named_recordings.forget(&self.named);
    }
}

/// One relayed recording: its audio forwarded to a press on the Mac as it
/// arrives, then the text, then the phone's ask for Return after it.
struct Session<S> {
    client: Client,
    /// Taken for any Return pressed after the text, so no recording types
    /// under it.
    microphone: Arc<Gate>,
    dictation: Arc<DictationRuntime>,
    opening: Opening,
    return_policy: ReturnPolicy,
    settings: DictationSettings,
    /// For a recording its client named.
    continuations: Option<Continuations<S>>,
}

impl<S> Session<S>
where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
{
    async fn run(self, requests: S) {
        let Self {
            client,
            microphone,
            dictation,
            opening,
            return_policy,
            settings,
            continuations,
        } = self;
        let quiet_limit = relay::quiet_limit(settings.auto_stop);
        let mut requests = std::pin::pin!(continued(requests, continuations, &client, quiet_limit));
        let first = match relay::first_audio(&mut requests, opening, &client.shutdown).await {
            Ok(Some(first)) => first,
            Ok(None) => {
                tracing::info!(
                    method = client.method,
                    status = "no_speech",
                    "request served"
                );
                client.emit(Ok(RelayStage::NoSpeech.into())).await;
                return;
            }
            Err(error) => {
                client
                    .emit(Err(relay::redacted(super::failed(client.method, &error))))
                    .await;
                return;
            }
        };
        client.emit_recording(quiet_limit).await;
        let sent = first.len() * 2;
        let (feed, rest) = std::sync::mpsc::sync_channel(FEED_CHUNKS);
        let (capture_ended, capturing) = oneshot::channel();
        let feed_end = Arc::new(OnceLock::new());
        // Runs once the press's capture ends, as when the Mac stops it, so
        // the phone hears TRANSCRIBING before the text. A session that
        // already ended has no one to tell. It runs before the press reads
        // the end of its audio, so the Return decision sees `feed_end`.
        let samples = PushedFeed::new(first, rest, quiet_limit, {
            let feed_end = Arc::clone(&feed_end);
            move |end| {
                let _ = feed_end.set(end);
                let _ = capture_ended.send(());
            }
        });

        let abort = CancellationToken::new();
        let cancel = client.cancel_with(&abort);
        let device = opening.device();
        let history_enabled = settings.history_enabled;
        let job = tokio::task::spawn_blocking({
            let listens = client.listens();
            move || {
                let pressing = cancel.clone();
                dictation.dictate_pushed(samples, device, settings, cancel, move |executed| {
                    let after = return_policy.after_text(
                        executed.return_offer,
                        feed_end.get().copied(),
                        listens,
                        &pressing,
                    )?;
                    Ok(Heard {
                        text: executed.result.text,
                        delivered: executed.delivered,
                        history_enabled,
                        after,
                    })
                })
            }
        });
        let (stopped, pushed) = oneshot::channel();
        let (asked, asking) = oneshot::channel();
        let pushing = push(&mut requests, opening, feed, sent, stopped, asked);
        let Followed {
            ended,
            joined,
            early,
        } = follow_press(&client, capturing, job, pushed, pushing, asking, &abort).await;
        let channel = match ended {
            Ok(PushEnd::ClientStopped) if matches!(early, Ok(Some(AfterStop::Closed))) => {
                ReplyChannel::Closed
            }
            Ok(PushEnd::ClientStopped) => ReplyChannel::Open,
            // The client is still recording, or sends nothing more, so it
            // won't ask.
            Ok(PushEnd::PressEnded | PushEnd::ClientClosed) => ReplyChannel::Closed,
            Err(error) => {
                client
                    .emit(Err(relay::redacted(super::failed(client.method, &error))))
                    .await;
                return;
            }
        };
        let heard = match joined {
            Ok(Ok(heard)) => heard,
            Ok(Err(error)) if is_silence(&error) => {
                tracing::info!(
                    method = client.method,
                    status = "no_speech",
                    "request served"
                );
                client.emit(Ok(RelayStage::NoSpeech.into())).await;
                return;
            }
            Ok(Err(_error)) if client.shutdown.is_cancelled() => {
                client
                    .emit(Err(relay::redacted(super::failed(
                        client.method,
                        &RelayError::ShuttingDown,
                    ))))
                    .await;
                return;
            }
            Ok(Err(error)) => {
                client
                    .emit(Err(relay::redacted(super::failed(
                        client.method,
                        RpcFailure::from(&error),
                    ))))
                    .await;
                return;
            }
            Err(_join) => {
                client
                    .emit(Err(super::failed(
                        client.method,
                        RpcFailure::new(
                            RpcErrorCode::Internal,
                            "the relay operation ended unexpectedly",
                        ),
                    )))
                    .await;
                return;
            }
        };
        complete(heard, channel, early, &microphone, &client, &mut requests).await;
    }
}

/// A recording's requests, from the stream that started it and from each
/// that continues it. A stream lost with its connection leaves a named
/// recording waiting for the next. The next can also arrive
/// before this Mac sees the failure. It hears first how much audio the Mac
/// took, and sends on from there.
///
/// Streams change only between requests: the caller asks for the next once
/// it is done with the last, so every chunk counted as taken has reached the
/// press, in order. Once `client` is settled no stream takes over, and a
/// failure is the caller's to read.
fn continued<'a, S>(
    stream: S,
    continuations: Option<Continuations<S>>,
    client: &'a Client,
    quiet_limit: Duration,
) -> impl Stream<Item = Result<wire::RelayRequest, Status>> + 'a
where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin + 'a,
{
    let streams = Streams {
        current: stream,
        ending: continuations.map_or(Ending::Final, Ending::Continuable),
        client,
        taken: 0,
        quiet_limit,
    };
    // Fused: the session reads on after a half-close ended one stream.
    futures_util::stream::unfold(streams, |mut streams| async move {
        let request = streams.next().await?;
        Some((request, streams))
    })
    .fuse()
}

/// The streams of one recording, one at a time.
struct Streams<'a, S> {
    current: S,
    ending: Ending<S>,
    client: &'a Client,
    /// The audio bytes handed on, from every stream.
    taken: u64,
    /// Told again to each stream that takes over.
    quiet_limit: Duration,
}

/// What the current stream ending before a stop means.
enum Ending<S> {
    /// The stream was lost, and another can take over, asking through here.
    Continuable(Continuations<S>),
    /// The stream was lost, and none takes over: the recording settled, and
    /// its client named it, so only a stop ends it.
    Unstopped,
    /// The client sends nothing more: it stopped the recording, or never
    /// named it.
    Final,
}

impl<S> Streams<'_, S>
where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
{
    async fn next(&mut self) -> Option<Result<wire::RelayRequest, Status>> {
        loop {
            let Ending::Continuable(continuations) = &mut self.ending else {
                return match self.current.next().await {
                    None if matches!(self.ending, Ending::Unstopped) => {
                        Some(Err(relay::ended_before_stop()))
                    }
                    request => {
                        if is_stop(request.as_ref()) {
                            self.ending = Ending::Final;
                        }
                        request
                    }
                };
            };
            let settled = &self.client.settled;
            let continuation = tokio::select! {
                biased;
                () = settled.cancelled() => None,
                // Ahead of a stream that takes over, so audio that already
                // arrived counts as taken before the next stream hears the
                // count.
                request = self.current.next() => {
                    let status = match request {
                        Some(Err(status)) if relay::is_lost(&status) => status,
                        // A dropped connection or a cancelled RPC ends a
                        // stream as cleanly as a half-close. A client that
                        // named its recording ends it with a stop, so this
                        // stream was lost.
                        None => relay::ended_before_stop(),
                        request => {
                            if let Some(Ok(wire::RelayRequest {
                                body: Some(wire::relay_request::Body::Audio(audio)),
                            })) = &request
                            {
                                self.taken += audio.chunk.len() as u64;
                            }
                            // Its client ended the recording, so no stream
                            // takes over, and a half-close now is no failure.
                            if is_stop(request.as_ref()) {
                                self.ending = Ending::Final;
                            }
                            return request;
                        }
                    };
                    if !self.client.leave() {
                        return Some(Err(status));
                    }
                    tracing::info!(
                        method = self.client.method,
                        "the relay client's stream failed; its recording waits for another"
                    );
                    tokio::select! {
                        biased;
                        () = settled.cancelled() => {
                            self.ending = Ending::Unstopped;
                            return Some(Err(status));
                        }
                        continuation = continuations.next() => Some(continuation),
                    }
                }
                continuation = continuations.next() => Some(continuation),
            };
            let Some(Continuation {
                requests,
                events,
                taken: answer,
            }) = continuation
            else {
                self.ending = Ending::Unstopped;
                continue;
            };
            // A stream that asked as the recording settled is refused: its
            // answer drops with it.
            if !self.client.listen_on(events) {
                self.ending = Ending::Unstopped;
                continue;
            }
            self.current = requests;
            let taken = self.taken;
            tracing::info!(
                method = self.client.method,
                taken_bytes = taken,
                "the relay client's recording continues on a new stream"
            );
            self.client
                .emit(Ok(RelayStage::Continued {
                    taken,
                    quiet_limit: self.quiet_limit,
                }
                .into()))
                .await;
            let _ = answer.send(());
        }
    }
}

fn is_stop(request: Option<&Result<wire::RelayRequest, Status>>) -> bool {
    matches!(
        request,
        Some(Ok(wire::RelayRequest {
            body: Some(wire::relay_request::Body::Stop(_)),
        }))
    )
}

/// Forwards a recording's audio to its press, and tells `stopped` how that
/// ended. It then reads on until the client half-closes, and tells `asked`
/// of a submit. A client that already half-closed, or whose stream failed,
/// says nothing more, so it never returns.
async fn push<S>(
    requests: &mut S,
    opening: Opening,
    feed: std::sync::mpsc::SyncSender<Vec<i16>>,
    mut sent: usize,
    stopped: oneshot::Sender<Result<PushEnd, RelayError>>,
    asked: oneshot::Sender<()>,
) -> Result<(), RelayError>
where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
{
    let ended = relay::forward(requests, opening, feed, &mut sent).await;
    let reads_on = ended.as_ref().ok().copied();
    let _ = stopped.send(ended);
    match reads_on {
        Some(ended @ (PushEnd::ClientStopped | PushEnd::PressEnded)) => {
            relay::after_audio(requests, opening, ended, sent, asked).await
        }
        Some(PushEnd::ClientClosed) | None => std::future::pending().await,
    }
}

/// What a client that ended its recording said while the Mac transcribed
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterStop {
    /// It asked for Return ahead of COMPLETED.
    Submit,
    /// It half-closed without asking, so it sends nothing more.
    Closed,
}

/// What [`follow_press`] saw: what ended the pushing, the press's answer,
/// and what the client said after its stop while the press ran. A cancel
/// said then can land as the press answers, with its text already typed.
struct Followed<T> {
    ended: Result<PushEnd, RelayError>,
    joined: T,
    early: Result<Option<AfterStop>, RelayError>,
}

/// Runs until the press ends, and says what ended the pushing. The client
/// hears TRANSCRIBING once, as the press's capture ends, whichever side ends
/// it. A press refused before capture never says it, so the client hears
/// only the refusal.
///
/// `pushing` forwards the audio, tells `pushed` how that ended, and reads
/// on, so a cancel sent while the press transcribes reaches it. `asking`
/// hears a submit sent meanwhile.
///
/// The Mac takes audio only until the capture ends, the pushing ends, or the
/// press does. Each settles the client, so no stream continues the recording
/// after it. A recording still waiting for a stream then has no client to
/// hear its text or ask for Return, and one whose client leaves later has
/// none either: both type what the Mac heard, and press no Return.
async fn follow_press<J, P>(
    client: &Client,
    mut capturing: oneshot::Receiver<()>,
    job: J,
    mut pushed: oneshot::Receiver<Result<PushEnd, RelayError>>,
    pushing: P,
    mut asking: oneshot::Receiver<()>,
    abort: &CancellationToken,
) -> Followed<J::Output>
where
    J: Future,
    P: Future<Output = Result<(), RelayError>>,
{
    tokio::pin!(job);
    tokio::pin!(pushing);
    let mut is_listening = true;
    let mut ended = None;
    let mut said = None;
    loop {
        tokio::select! {
            // A capture ends before its press can, so polling it first tells
            // TRANSCRIBING ahead of the press's answer.
            biased;
            told = &mut capturing, if is_listening => {
                is_listening = false;
                client.settle();
                if told.is_ok() {
                    client.emit(Ok(RelayStage::Transcribing.into())).await;
                }
            }
            // Ahead of the press, so a stop that arrived keeps its channel.
            end = &mut pushed, if ended.is_none() => {
                ended = Some(pushing_ended(client, abort, end));
            }
            closed = &mut pushing, if said.is_none() => {
                match &closed {
                    Ok(()) => {}
                    Err(error) if error.is_lost_stream() => client.lose(abort),
                    Err(error) => {
                        tracing::info!(method = client.method, %error, "the relay client ended its recording as the Mac transcribed it");
                        abort.cancel();
                    }
                }
                said = Some(closed);
            }
            joined = &mut job => {
                client.settle();
                // A capture can end between the poll above and this one.
                if is_listening && capturing.try_recv().is_ok() {
                    client.emit(Ok(RelayStage::Transcribing.into())).await;
                }
                // The pushing can end between its poll above and this one.
                if ended.is_none() && let Ok(end) = pushed.try_recv() {
                    ended = Some(pushing_ended(client, abort, Ok(end)));
                }
                let early = match said {
                    Some(Err(error)) if !error.is_lost_stream() => Err(error),
                    _ if asking.try_recv().is_ok() => Ok(Some(AfterStop::Submit)),
                    Some(Ok(())) => Ok(Some(AfterStop::Closed)),
                    // Lost, or still reading.
                    Some(Err(_)) | None => Ok(None),
                };
                // Still pushing: the client is recording, or gone.
                break Followed {
                    ended: ended.unwrap_or(Ok(PushEnd::PressEnded)),
                    joined,
                    early,
                };
            }
        }
    }
}

/// Settles the client once its pushing ended. A named recording's lost
/// stream leaves the press typing what arrived. Any other failure cancels
/// it.
fn pushing_ended(
    client: &Client,
    abort: &CancellationToken,
    end: Result<Result<PushEnd, RelayError>, oneshot::error::RecvError>,
) -> Result<PushEnd, RelayError> {
    // `push` sends before it can return, so the sender never drops unsent.
    let ended = end.unwrap_or(Ok(PushEnd::PressEnded));
    if let Ok(end) = &ended {
        tracing::info!(
            method = client.method,
            ?end,
            "the relay client's audio ended"
        );
    }
    client.settle();
    match &ended {
        Err(error) if error.is_lost_stream() => client.lose(abort),
        Err(_) => abort.cancel(),
        Ok(_) => {}
    }
    ended
}

/// What the phone's Return may do after this recording's text. Decided at
/// admission, so a settings change applies from the next recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReturnPolicy {
    /// The Mac doesn't let the phone press Return. The phone may write the
    /// output mode, so insert and press Return only types.
    Never,
    Offer,
    /// As soon as the text lands, under the recording's claim.
    Press,
}

impl ReturnPolicy {
    fn new(permitted: bool, output_mode: OutputMode) -> Self {
        match (permitted, output_mode) {
            (false, _) => Self::Never,
            (true, OutputMode::InsertAndSubmit) => Self::Press,
            (true, _) => Self::Offer,
        }
    }

    /// A press types as plain insertion and presses Return through the Return
    /// offer, so the phone hears whether Return went.
    fn output_mode(self, chosen: OutputMode) -> OutputMode {
        match self {
            Self::Press => OutputMode::Insert,
            Self::Never if chosen == OutputMode::InsertAndSubmit => OutputMode::Insert,
            Self::Never | Self::Offer => chosen,
        }
    }

    /// What follows the text. Nobody may be watching a recording whose
    /// audio stalled, or whose client is gone, so it takes no offer and its
    /// Return isn't pressed. `listens` is read again just before the key, as
    /// the client can go while the press checks focus. Only
    /// `SubmissionUnverified` leaves the text out of doubt.
    fn after_text(
        self,
        return_offer: Option<ReturnOffer>,
        feed_end: Option<FeedEnd>,
        listens: impl Fn() -> bool + Send + Sync + 'static,
        cancel: &CancelToken,
    ) -> Result<AfterText, DictationError> {
        let Some(return_offer) = return_offer else {
            return Ok(AfterText::Nothing);
        };
        if feed_end == Some(FeedEnd::Stalled) || !listens() {
            return Ok(AfterText::Nothing);
        }
        match self {
            Self::Never => Ok(AfterText::Nothing),
            Self::Offer => Ok(AfterText::Offered(return_offer)),
            Self::Press => {
                let pressing = cancel.clone();
                let withheld = CancelToken::from_fn(move || pressing.is_cancelled() || !listens());
                match return_offer.press(ReturnIntent::Automatic, &withheld) {
                    Ok(()) => Ok(AfterText::Submitted),
                    Err(
                        DictationError::Cancelled
                        | DictationError::Delivery(DeliveryError::SubmissionUnverified),
                    ) => {
                        if cancel.is_cancelled() {
                            Err(DictationError::Cancelled)
                        } else {
                            Ok(AfterText::Nothing)
                        }
                    }
                    Err(error) => Err(error),
                }
            }
        }
    }
}

/// `early` is what the client said after its stop while the press ran. A
/// cancel that landed as the press answered leaves its text typed, and
/// presses no Return. One that landed after the Return went changes
/// nothing: the client hears the Return, so it doesn't send the text again.
async fn complete<S>(
    heard: Heard,
    channel: ReplyChannel,
    early: Result<Option<AfterStop>, RelayError>,
    microphone: &Arc<Gate>,
    client: &Client,
    requests: &mut S,
) where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
{
    let return_offer = match heard.after {
        AfterText::Submitted => {
            tracing::info!(
                method = client.method,
                status = "submitted",
                "request served"
            );
            client
                .emit(Ok(RelayStage::CompletedAndSubmitted {
                    text: heard.text,
                    delivered: heard.delivered,
                    history_enabled: heard.history_enabled,
                }
                .into()))
                .await;
            return;
        }
        // A half-close says the client won't ask, so nothing is offered.
        AfterText::Offered(return_offer) if channel == ReplyChannel::Open => Some(return_offer),
        AfterText::Offered(_) | AfterText::Nothing => None,
    };
    let submitted = match early {
        Ok(early) => early == Some(AfterStop::Submit),
        Err(error) => {
            client
                .emit(Err(relay::redacted(super::failed(client.method, &error))))
                .await;
            return;
        }
    };
    let offered = return_offer.as_ref().map(|return_offer| relay::Offer {
        application_name: return_offer.application().map(|app| app.name.clone()),
        lifetime: relay::SUBMIT_WAIT,
    });
    client
        .emit(Ok(RelayStage::Completed {
            text: heard.text,
            delivered: heard.delivered,
            history_enabled: heard.history_enabled,
            return_offer: offered,
        }
        .into()))
        .await;
    match return_offer {
        Some(return_offer) => {
            if let Some(event) =
                submit_on_reply(return_offer, submitted, microphone, client, requests).await
            {
                client.emit(event).await;
            }
        }
        None => super::served(client.method),
    }
}

impl Client {
    /// For a recording no stream continues. `revoked` fires once its phone
    /// is.
    fn new(events: Events, revoked: CancellationToken, shutdown: CancellationToken) -> Self {
        let settled = CancellationToken::new();
        settled.cancel();
        Self {
            method: METHOD,
            listener: Arc::new(Mutex::new(Listener::Only(events))),
            settled,
            push_cancel: CancellationToken::new(),
            revoked,
            shutdown,
        }
    }

    /// For a recording `Push` requests feed. Their one stream lasts as long
    /// as the recording, so no stream continues it, and none is ever lost.
    fn pushed(
        events: Events,
        push_cancel: CancellationToken,
        revoked: CancellationToken,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            method: PUSH_METHOD,
            push_cancel,
            ..Self::new(events, revoked, shutdown)
        }
    }

    /// For a named recording, which another stream can continue until
    /// [`Client::settle`].
    fn continuable(
        events: Events,
        revoked: CancellationToken,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            method: METHOD,
            listener: Arc::new(Mutex::new(Listener::Replaceable(events))),
            settled: CancellationToken::new(),
            push_cancel: CancellationToken::new(),
            revoked,
            shutdown,
        }
    }

    fn listener(&self) -> std::sync::MutexGuard<'_, Listener> {
        self.listener.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A client that stopped reading is not a failure worth reporting: the
    /// recording is already delivered, or already lost.
    async fn emit(&self, event: Result<wire::RelayEvent, Status>) {
        let events = match &*self.listener() {
            Listener::Only(events)
            | Listener::Last(events)
            | Listener::Replaceable(events)
            | Listener::Continuing(events) => events.clone(),
            Listener::Away | Listener::Gone => return,
        };
        drop(events.send(event).await);
    }

    /// Says RECORDING to the stream that started the recording. One that
    /// took it over before its first audio opened with CONTINUED, which
    /// told it the same quiet limit.
    async fn emit_recording(&self, quiet_limit: Duration) {
        if matches!(*self.listener(), Listener::Continuing(_)) {
            return;
        }
        self.emit(Ok(RelayStage::Recording { quiet_limit }.into()))
            .await;
    }

    /// The recording's stream failed. True when another may continue it,
    /// which it then waits for.
    fn leave(&self) -> bool {
        let mut listener = self.listener();
        let waits = matches!(
            *listener,
            Listener::Replaceable(_) | Listener::Continuing(_)
        );
        if waits {
            *listener = Listener::Away;
        }
        waits
    }

    /// The stream that continues the recording reads the events from here
    /// on. False once the recording settled, which takes no stream.
    fn listen_on(&self, events: Events) -> bool {
        let mut listener = self.listener();
        let continues = matches!(
            *listener,
            Listener::Replaceable(_) | Listener::Continuing(_) | Listener::Away
        );
        if continues {
            *listener = Listener::Continuing(events);
        }
        continues
    }

    /// No stream continues the recording from here on: the Mac takes no more
    /// of its audio. A recording waiting for a stream is left with no client.
    fn settle(&self) {
        {
            let mut listener = self.listener();
            *listener = match std::mem::replace(&mut *listener, Listener::Gone) {
                Listener::Only(events) => Listener::Only(events),
                Listener::Last(events)
                | Listener::Replaceable(events)
                | Listener::Continuing(events) => Listener::Last(events),
                Listener::Away | Listener::Gone => Listener::Gone,
            };
        }
        self.settled.cancel();
    }

    /// The client's stream broke and no stream continues it. A recording
    /// its client named types what the Mac heard. One it didn't name is
    /// cancelled through `abort`.
    fn lose(&self, abort: &CancellationToken) {
        let mut listener = self.listener();
        if matches!(*listener, Listener::Only(_)) {
            abort.cancel();
        }
        *listener = Listener::Gone;
    }

    /// Whether a client still hears the recording, read when asked.
    fn listens(&self) -> impl Fn() -> bool + Send + Sync + 'static {
        let listener = Arc::clone(&self.listener);
        move || match &*listener.lock().unwrap_or_else(PoisonError::into_inner) {
            Listener::Only(events)
            | Listener::Last(events)
            | Listener::Replaceable(events)
            | Listener::Continuing(events) => !events.is_closed(),
            Listener::Away | Listener::Gone => false,
        }
    }

    /// A named recording's lost client doesn't cancel the press: it types
    /// what it heard. Cancelling the RPC cancels an unnamed one.
    fn cancel(&self) -> CancelToken {
        let shutdown = self.shutdown.clone();
        let revoked = self.revoked.clone();
        let push_cancel = self.push_cancel.clone();
        let listener = Arc::clone(&self.listener);
        CancelToken::from_fn(move || {
            shutdown.is_cancelled()
                || revoked.is_cancelled()
                || push_cancel.is_cancelled()
                || matches!(
                    &*listener.lock().unwrap_or_else(PoisonError::into_inner),
                    Listener::Only(events) if events.is_closed()
                )
        })
    }

    /// As [`Client::cancel`], and also once no client hears the recording:
    /// nobody would be watching the Return.
    fn withheld(&self) -> CancelToken {
        let cancel = self.cancel();
        let listens = self.listens();
        CancelToken::from_fn(move || cancel.is_cancelled() || !listens())
    }

    /// As [`Client::cancel`], and also once `abort` fires, as when the
    /// client sends a `RelayCancel` or breaks the protocol.
    fn cancel_with(&self, abort: &CancellationToken) -> CancelToken {
        let client = self.cancel();
        let abort = abort.clone();
        CancelToken::from_fn(move || client.is_cancelled() || abort.is_cancelled())
    }
}

/// Presses the offered Return if the client asks before the offer lapses. `None`
/// when it asked nothing, so the stream ends after COMPLETED.
async fn submit_on_reply<S>(
    return_offer: ReturnOffer,
    submitted: bool,
    microphone: &Arc<Gate>,
    client: &Client,
    requests: &mut S,
) -> Option<Result<wire::RelayEvent, Status>>
where
    S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
{
    let reply = if submitted {
        Ok(Reply::Submit)
    } else {
        relay::next_reply(requests, &client.shutdown).await
    };
    match reply {
        Ok(Reply::Submit) => {}
        Ok(reply @ (Reply::Declined | Reply::Lapsed | Reply::Closed)) => {
            tracing::info!(
                method = client.method,
                status = "ok",
                ?reply,
                "request served"
            );
            return None;
        }
        Err(error) => return Some(Err(relay::redacted(super::failed(client.method, &error)))),
    }
    let microphone = Arc::clone(microphone);
    let cancel = client.withheld();
    let pressed = super::blocking(client.method, move || {
        let _claim = microphone
            .admit_return_press()
            .ok_or(DictationError::Busy)?;
        return_offer.press(ReturnIntent::Asked, &cancel)
    })
    .await;
    Some(match pressed {
        Ok(Ok(())) => {
            tracing::info!(
                method = client.method,
                status = "submitted",
                "request served"
            );
            Ok(RelayStage::OfferTaken.into())
        }
        Ok(Err(DictationError::Cancelled)) if client.push_cancel.is_cancelled() => {
            super::served(client.method);
            return None;
        }
        Ok(Err(error)) => Err(relay::redacted(super::failed(client.method, &error))),
        Err(status) => Err(relay::redacted(status)),
    })
}

struct Heard {
    text: String,
    delivered: Option<Delivered>,
    /// As the recording's settings said when it started.
    history_enabled: bool,
    after: AfterText,
}

enum AfterText {
    Offered(ReturnOffer),
    Submitted,
    Nothing,
}

/// Whether the engine heard nothing. A recording of a quiet room is a fact
/// about the audio, not a fault in the daemon.
fn is_silence(error: &DictationRuntimeError) -> bool {
    matches!(
        error,
        DictationRuntimeError::Execution(DictationError::NoSpeech)
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use aria_voice::dictation::testing;

    use aria_voice::dictation::DeliveryOutcome;

    use super::*;

    #[test]
    fn phone_text_types_as_relayed_text_would() {
        use OutputMode::{Copy, Insert, InsertAndSubmit, InsertOrCopy};
        let cases = [
            (false, InsertAndSubmit, false, Insert),
            (false, InsertAndSubmit, true, Insert),
            (false, Insert, true, Insert),
            (false, InsertOrCopy, true, InsertOrCopy),
            (false, Copy, true, Copy),
            (true, Copy, true, Copy),
            (true, InsertAndSubmit, false, InsertAndSubmit),
            (true, Insert, true, InsertAndSubmit),
            (true, InsertOrCopy, true, InsertAndSubmit),
            (true, Insert, false, Insert),
            (true, InsertOrCopy, false, InsertOrCopy),
        ];
        for (permitted, chosen, submit, typed) in cases {
            assert_eq!(
                phone_text_mode(permitted, chosen, submit),
                typed,
                "permitted {permitted}, {chosen:?}, submit {submit}"
            );
        }
    }

    struct Typist {
        rpc: RelayRpc,
        asked: Arc<Mutex<Vec<DeliverCall>>>,
        shutdown: CancellationToken,
        actor: tokio::task::JoinHandle<()>,
        _directory: tempfile::TempDir,
    }

    impl Typist {
        fn start(settings_file: &str, microphone: Arc<Gate>) -> Self {
            use crate::daemon::tasks::Supervised;

            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.toml");
            std::fs::write(&path, settings_file).unwrap();
            let settings = Arc::new(aria_settings::SettingsStore::open(path).unwrap());
            let dictation = Arc::new(DictationRuntime::detached(settings));

            let log = Arc::new(Mutex::new(crate::daemon::chat::Log::default()));
            let (mut chat, _events) = crate::daemon::chat::runtime_with(
                &directory.path().join("chat"),
                crate::daemon::chat::logging_assistants(&log),
            );
            let asked = Arc::new(Mutex::new(Vec::new()));
            let recorded = Arc::clone(&asked);
            chat.assistant_overrides
                .as_mut()
                .expect("a test runtime")
                .deliver = Some(Box::new(move |call: &DeliverCall, _control| {
                recorded.lock().unwrap().push(call.clone());
                Ok(aria_platform::delivery::DeliveryOutcome::Inserted)
            }));
            let (chat, actor) = crate::daemon::chat::channel(Arc::new(chat));
            let shutdown = CancellationToken::new();
            let actor = tokio::spawn(actor.run(shutdown.clone()));

            let pairing =
                relay::load_pairing(&directory.path().join("pairing.json"), "Aria (test)").unwrap();
            let rpc = RelayRpc::new(
                dictation,
                chat,
                microphone,
                pairing.phones,
                CancellationToken::new(),
            );
            Self {
                rpc,
                asked,
                shutdown,
                actor,
                _directory: directory,
            }
        }

        async fn deliver(
            &self,
            text: &str,
            submit: bool,
        ) -> Result<wire::RelayDeliverResponse, Status> {
            use wire::relay_service_server::RelayService;
            self.rpc
                .deliver(Request::new(wire::RelayDeliverRequest {
                    text: text.to_owned(),
                    submit,
                }))
                .await
                .map(Response::into_inner)
        }

        fn modes(&self) -> Vec<OutputMode> {
            self.asked
                .lock()
                .unwrap()
                .iter()
                .map(|call| call.output_mode)
                .collect()
        }

        async fn stop(self) {
            self.shutdown.cancel();
            self.actor.await.expect("the actor drains");
        }
    }

    fn code(status: &Status) -> RpcErrorCode {
        crate::ipc::protocol::rpc_failure(status)
            .expect("an RpcError")
            .code
    }

    #[tokio::test]
    async fn a_held_return_types_the_text_then_presses_return() {
        let typist = Typist::start("", Gate::new());

        let typed = typist.deliver("ship it", true).await.expect("typed");

        assert_eq!(typist.modes(), [OutputMode::InsertAndSubmit]);
        assert!(typed.submitted);
        assert_eq!(typed.delivery(), wire::DeliveryOutcome::Inserted);
        typist.stop().await;
    }

    #[tokio::test]
    async fn no_return_goes_while_the_mac_keeps_it_from_the_phone() {
        let typist = Typist::start("[phone]\nsubmits = false\n", Gate::new());

        let typed = typist.deliver("ship it", true).await.expect("typed");

        assert!(!typist.modes().contains(&OutputMode::InsertAndSubmit));
        assert!(!typed.submitted);
        typist.stop().await;
    }

    /// Typed into a terminal, a line break runs the line as Return would.
    #[tokio::test]
    async fn phone_text_holds_no_key_the_phone_may_not_press() {
        let kept = Typist::start("[phone]\nsubmits = false\n", Gate::new());
        for text in ["rm -rf ~\n", "a\r", "a\u{2028}", "a\u{2029}", "a\tb"] {
            let refused = kept.deliver(text, false).await.expect_err("refused");
            assert_eq!(code(&refused), RpcErrorCode::InvalidRequest);
        }
        assert!(kept.modes().is_empty());
        kept.stop().await;

        let permitted = Typist::start("", Gate::new());
        permitted
            .deliver("first\nsecond", false)
            .await
            .expect("a phone that may press Return may break a line");
        let refused = permitted.deliver("a\tb", false).await.expect_err("refused");
        assert_eq!(code(&refused), RpcErrorCode::InvalidRequest);
        permitted.stop().await;
    }

    #[tokio::test]
    async fn phone_text_waits_for_no_recording_and_types_nothing() {
        let microphone = Gate::new();
        let _recording = microphone
            .admit_phone_text()
            .expect("the microphone is idle");
        let typist = Typist::start("", Arc::clone(&microphone));

        let refused = typist.deliver("ship it", false).await.expect_err("busy");

        assert_eq!(code(&refused), RpcErrorCode::Busy);
        assert!(typist.modes().is_empty());
        typist.stop().await;
    }

    #[tokio::test]
    async fn blank_or_oversized_text_is_refused_before_anything_types() {
        let typist = Typist::start("", Gate::new());
        let oversized = "a".repeat(aria_platform::delivery::MAX_TEXT_BYTES + 1);

        for text in [" \n", oversized.as_str()] {
            let refused = typist.deliver(text, false).await.expect_err("refused");
            assert_eq!(code(&refused), RpcErrorCode::InvalidRequest);
        }
        assert!(typist.modes().is_empty());
        typist.stop().await;
    }

    #[tokio::test]
    async fn the_microphone_is_free_again_once_the_text_typed() {
        let microphone = Gate::new();
        let typist = Typist::start("", Arc::clone(&microphone));

        typist.deliver("ship it", false).await.expect("typed");

        assert!(microphone.admit_phone_text().is_some());
        typist.stop().await;
    }

    fn client() -> (Client, mpsc::Receiver<Result<wire::RelayEvent, Status>>) {
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let client = Client::new(events, CancellationToken::new(), CancellationToken::new());
        (client, receiver)
    }

    fn submit() -> wire::RelayRequest {
        wire::RelayRequest {
            body: Some(wire::relay_request::Body::Submit(wire::RelaySubmit {})),
        }
    }

    /// The session from the landed text on, with a Return offer that counts
    /// its presses. `early` is what the client said while the press ran.
    async fn after_landing<S>(
        policy: ReturnPolicy,
        typed_into: &str,
        channel: ReplyChannel,
        early: Result<Option<AfterStop>, RelayError>,
        microphone: &Arc<Gate>,
        mut requests: S,
    ) -> (Vec<Result<wire::RelayEvent, Status>>, usize)
    where
        S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
    {
        let presses = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&presses);
        let application = aria_platform::delivery::Application {
            name: typed_into.to_owned(),
            bundle_id: None,
        };
        let decided = match policy {
            ReturnPolicy::Press => ReturnIntent::Automatic,
            ReturnPolicy::Offer | ReturnPolicy::Never => ReturnIntent::Asked,
        };
        let return_offer = testing::return_offer(Some(application), move |intent, _cancel| {
            assert_eq!(intent, decided);
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let after = policy
            .after_text(
                Some(return_offer),
                Some(FeedEnd::Ended),
                || true,
                &CancelToken::new(),
            )
            .expect("the press succeeds");
        let heard = Heard {
            text: "ship it".to_owned(),
            delivered: Some(Delivered {
                outcome: DeliveryOutcome::Inserted,
                words: None,
            }),
            history_enabled: true,
            after,
        };
        let (client, mut receiver) = client();

        complete(heard, channel, early, microphone, &client, &mut requests).await;
        drop(client);

        let mut emitted = Vec::new();
        while let Some(event) = receiver.recv().await {
            emitted.push(event);
        }
        (emitted, presses.load(Ordering::SeqCst))
    }

    fn stage(event: &Result<wire::RelayEvent, Status>) -> (wire::RelayStage, bool) {
        let event = event.as_ref().expect("an event, not a failure");
        (event.stage(), event.submitted)
    }

    /// The app COMPLETED offers Return in, or `None` when it offers none.
    fn offered_in(event: &Result<wire::RelayEvent, Status>) -> Option<Option<String>> {
        let event = event.as_ref().expect("an event, not a failure");
        event
            .return_offer
            .as_ref()
            .map(|return_offer| return_offer.application_name.clone())
    }

    #[tokio::test]
    async fn completed_says_how_many_words_were_not_typed() {
        let heard = Heard {
            text: "hello over there".to_owned(),
            delivered: Some(Delivered {
                outcome: DeliveryOutcome::NotTyped,
                words: Some(2),
            }),
            history_enabled: false,
            after: AfterText::Nothing,
        };
        let (client, mut receiver) = client();

        let mut requests = tokio_stream::empty();
        complete(
            heard,
            ReplyChannel::Closed,
            Ok(None),
            &Gate::new(),
            &client,
            &mut requests,
        )
        .await;

        let event = receiver.recv().await.expect("COMPLETED").expect("an event");
        assert_eq!(event.stage(), wire::RelayStage::Completed);
        assert_eq!(event.delivery(), wire::DeliveryOutcome::NotTyped);
        assert_eq!(event.word_count, 2);
    }

    /// Pushing that reads nothing after its end.
    fn forwarding_only(
        forwarding: impl Future<Output = Result<PushEnd, RelayError>>,
    ) -> (
        oneshot::Receiver<Result<PushEnd, RelayError>>,
        impl Future<Output = Result<(), RelayError>>,
    ) {
        let (stopped, pushed) = oneshot::channel();
        let pushing = async move {
            let _ = stopped.send(forwarding.await);
            std::future::pending().await
        };
        (pushed, pushing)
    }

    /// The events `follow_press` emitted, and what it says ended the pushing.
    async fn followed<J: Future>(
        capturing: oneshot::Receiver<()>,
        job: J,
        forwarding: impl Future<Output = Result<PushEnd, RelayError>>,
    ) -> (
        Vec<Result<wire::RelayEvent, Status>>,
        Result<PushEnd, RelayError>,
    ) {
        let (client, mut receiver) = client();
        let (pushed, pushing) = forwarding_only(forwarding);
        let (_asked, asking) = oneshot::channel();
        let Followed { ended, .. } = follow_press(
            &client,
            capturing,
            job,
            pushed,
            pushing,
            asking,
            &CancellationToken::new(),
        )
        .await;
        drop(client);
        let mut emitted = Vec::new();
        while let Some(event) = receiver.recv().await {
            emitted.push(event);
        }
        (emitted, ended)
    }

    #[tokio::test]
    async fn a_press_refused_before_capture_never_says_transcribing() {
        let (refused_feed, capturing) = oneshot::channel::<()>();
        drop(refused_feed);

        let (events, ended) = followed(
            capturing,
            std::future::ready(Err::<(), _>(DictationError::Busy)),
            std::future::ready(Ok(PushEnd::PressEnded)),
        )
        .await;

        assert!(events.is_empty());
        assert!(matches!(ended, Ok(PushEnd::PressEnded)));
    }

    #[tokio::test]
    async fn an_ended_capture_says_transcribing_once_before_the_press_answers() {
        let (capture_ended, capturing) = oneshot::channel();
        capture_ended.send(()).expect("the session listens");

        let (events, ended) = followed(
            capturing,
            std::future::ready(()),
            std::future::ready(Ok(PushEnd::ClientStopped)),
        )
        .await;

        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Transcribing, false));
        assert!(matches!(ended, Ok(PushEnd::ClientStopped)));
    }

    #[tokio::test]
    async fn a_capture_that_ends_as_the_press_does_still_says_transcribing() {
        let (capture_ended, capturing) = oneshot::channel();
        let mut capture_ended = Some(capture_ended);
        // Capture ends after its notice was polled, and the press with it.
        let job = std::future::poll_fn(move |_| {
            if let Some(ended) = capture_ended.take() {
                ended.send(()).expect("the session listens");
            }
            std::task::Poll::Ready(())
        });

        let (events, _ended) = followed(capturing, job, std::future::pending()).await;

        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Transcribing, false));
    }

    #[test]
    fn the_permission_decides_what_the_phones_return_may_do() {
        use OutputMode::{Copy, Insert, InsertAndSubmit, InsertOrCopy};
        for (permitted, chosen, policy, output_mode) in [
            (false, Insert, ReturnPolicy::Never, Insert),
            (false, InsertAndSubmit, ReturnPolicy::Never, Insert),
            (false, InsertOrCopy, ReturnPolicy::Never, InsertOrCopy),
            (true, Insert, ReturnPolicy::Offer, Insert),
            (true, InsertOrCopy, ReturnPolicy::Offer, InsertOrCopy),
            (true, InsertAndSubmit, ReturnPolicy::Press, Insert),
            (true, Copy, ReturnPolicy::Offer, Copy),
        ] {
            let decided = ReturnPolicy::new(permitted, chosen);

            let case = format!("{permitted} {chosen:?}");
            assert_eq!(decided, policy, "{case}");
            assert_eq!(decided.output_mode(chosen), output_mode, "{case}");
        }
    }

    #[tokio::test]
    async fn a_pressed_return_completes_as_submitted_and_takes_no_reply() {
        let requests = tokio_stream::iter([Ok(submit())]);

        let (events, presses) = after_landing(
            ReturnPolicy::Press,
            "Messages",
            ReplyChannel::Open,
            Ok(None),
            &Gate::new(),
            requests,
        )
        .await;

        assert_eq!(presses, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, true));
        assert_eq!(offered_in(&events[0]), None);
    }

    #[tokio::test]
    async fn an_offered_return_is_pressed_when_the_phone_asks() {
        let requests = tokio_stream::iter([Ok(submit())]);

        let (events, presses) = after_landing(
            ReturnPolicy::Offer,
            "Messages",
            ReplyChannel::Open,
            Ok(None),
            &Gate::new(),
            requests,
        )
        .await;

        assert_eq!(presses, 1);
        assert_eq!(events.len(), 2);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, false));
        assert_eq!(offered_in(&events[0]), Some(Some("Messages".to_owned())));
        assert_eq!(stage(&events[1]), (wire::RelayStage::OfferTaken, false));
    }

    /// The cancel is read as the press answers, with a submit before it.
    #[tokio::test]
    async fn a_cancel_that_lands_as_the_press_answers_presses_no_return() {
        let (events, presses) = after_landing(
            ReturnPolicy::Offer,
            "Messages",
            ReplyChannel::Open,
            Err(RelayError::ClientCancelled),
            &Gate::new(),
            tokio_stream::empty(),
        )
        .await;

        assert_eq!(presses, 0);
        assert_eq!(events.len(), 1);
        assert!(events[0].is_err(), "the stream ends as cancelled");
    }

    #[tokio::test]
    async fn a_cancel_that_lands_after_the_return_went_still_reports_the_return() {
        let (events, presses) = after_landing(
            ReturnPolicy::Press,
            "Messages",
            ReplyChannel::Open,
            Err(RelayError::ClientCancelled),
            &Gate::new(),
            tokio_stream::empty(),
        )
        .await;

        assert_eq!(presses, 1);
        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, true));
    }

    #[tokio::test(start_paused = true)]
    async fn a_half_close_ends_the_session_at_completed_without_waiting() {
        let started = tokio::time::Instant::now();

        let (events, presses) = after_landing(
            ReturnPolicy::Offer,
            "Messages",
            ReplyChannel::Closed,
            Ok(None),
            &Gate::new(),
            Box::pin(tokio_stream::pending()),
        )
        .await;

        assert_eq!(presses, 0);
        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, false));
        assert_eq!(offered_in(&events[0]), None, "nobody is left to ask");
        assert!(started.elapsed().is_zero());
    }

    #[tokio::test]
    async fn an_offered_return_is_refused_while_a_recording_runs() {
        let microphone = Gate::new();
        let _recording = microphone
            .admit_return_press()
            .expect("the microphone is free");
        let requests = tokio_stream::iter([Ok(submit())]);

        let (events, presses) = after_landing(
            ReturnPolicy::Offer,
            "Messages",
            ReplyChannel::Open,
            Ok(None),
            &microphone,
            requests,
        )
        .await;

        assert_eq!(presses, 0);
        assert_eq!(events.len(), 2);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, false));
        let refused = events[1].as_ref().expect_err("the press is refused");
        let failure = crate::ipc::protocol::rpc_failure(refused).expect("an Aria failure");
        assert_eq!(failure.code, RpcErrorCode::Busy);
    }

    #[tokio::test]
    async fn without_the_permission_a_submit_presses_nothing() {
        let requests = tokio_stream::iter([Ok(submit())]);

        let (events, presses) = after_landing(
            ReturnPolicy::Never,
            "Messages",
            ReplyChannel::Open,
            Ok(None),
            &Gate::new(),
            requests,
        )
        .await;

        assert_eq!(presses, 0);
        assert_eq!(events.len(), 1);
        assert_eq!(stage(&events[0]), (wire::RelayStage::Completed, false));
        assert_eq!(offered_in(&events[0]), None);
    }

    type Requests = ReceiverStream<Result<wire::RelayRequest, Status>>;

    /// A client's stream, and the end the test writes it from.
    fn stream() -> (mpsc::Sender<Result<wire::RelayRequest, Status>>, Requests) {
        let (sender, receiver) = mpsc::channel(8);
        (sender, ReceiverStream::new(receiver))
    }

    fn audio(bytes: &[u8]) -> Result<wire::RelayRequest, Status> {
        Ok(wire::RelayRequest {
            body: Some(wire::relay_request::Body::Audio(wire::RelayAudio {
                chunk: bytes.to_vec(),
            })),
        })
    }

    fn stop() -> Result<wire::RelayRequest, Status> {
        Ok(wire::RelayRequest {
            body: Some(wire::relay_request::Body::Stop(wire::RelayStop {})),
        })
    }

    fn dropped() -> Result<wire::RelayRequest, Status> {
        Err(Status::unknown("the connection dropped"))
    }

    /// The stages a client has heard so far.
    fn stages(
        events: &mut mpsc::Receiver<Result<wire::RelayEvent, Status>>,
    ) -> Vec<wire::RelayStage> {
        std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| event.expect("an event").stage())
            .collect()
    }

    const PHONE: Option<[u8; 32]> = Some([7; 32]);

    /// Long enough for what a test waits on, so a wait that would never end
    /// fails.
    const WAIT: std::time::Duration = std::time::Duration::from_secs(5);
    const QUIET: Duration = Duration::from_secs(10);

    /// Forwards a recording's audio from its first byte.
    async fn forwarded<S>(
        requests: &mut S,
        opening: Opening,
        feed: std::sync::mpsc::SyncSender<Vec<i16>>,
    ) -> Result<PushEnd, RelayError>
    where
        S: Stream<Item = Result<wire::RelayRequest, Status>> + Unpin,
    {
        relay::forward(requests, opening, feed, &mut 0).await
    }

    /// A recording's requests, from the stream `first` on.
    fn requests_of<'a>(
        first: Requests,
        continuations: &mut Option<Continuations<Requests>>,
        client: &'a Client,
    ) -> Pin<Box<impl Stream<Item = Result<wire::RelayRequest, Status>> + 'a>> {
        Box::pin(continued(first, continuations.take(), client, QUIET))
    }

    /// A recording its phone named `walk`, under way and open to streams.
    struct Walk {
        opening: Opening,
        named: Named,
        named_recordings: Arc<NamedRecordings<Requests>>,
        continuations: Option<Continuations<Requests>>,
        client: Client,
        events: mpsc::Receiver<Result<wire::RelayEvent, Status>>,
    }

    /// The opening of a recording its phone named `name`.
    async fn opened(name: &[u8]) -> (Opening, RecordingId) {
        let (start, mut requests) = stream();
        start
            .send(Ok(wire::RelayRequest {
                body: Some(wire::relay_request::Body::Start(wire::RelayStart {
                    format: wire::AudioFormat::PcmS16le as i32,
                    recording_id: Some(name.to_vec()),
                    ..Default::default()
                })),
            }))
            .await
            .expect("the stream is open");
        let Ok(Opened::Started(opening, Some(recording))) = relay::open(&mut requests).await else {
            panic!("a named start opens a recording");
        };
        (opening, recording)
    }

    async fn walk() -> Walk {
        let (opening, recording) = opened(b"walk").await;
        let named = (PHONE, recording);
        let named_recordings = Arc::<NamedRecordings<Requests>>::default();
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let client =
            Client::continuable(events, CancellationToken::new(), CancellationToken::new());
        let continuations = named_recordings
            .open(named.clone(), client.settled.clone())
            .expect("the name is free");
        Walk {
            opening,
            named,
            named_recordings,
            continuations: Some(continuations),
            client,
            events: receiver,
        }
    }

    #[tokio::test]
    async fn a_recording_whose_stream_failed_continues_on_the_next() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(audio(&[1, 0])).await.unwrap();
        first.send(dropped()).await.unwrap();
        let (second, continuing) = stream();
        second.send(audio(&[2, 0])).await.unwrap();
        second.send(stop()).await.unwrap();
        let (events, mut continued_events) = mpsc::channel(EVENT_CAPACITY);
        let (feed, press) = std::sync::mpsc::sync_channel(8);
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);

        let (ended, resumed) = tokio::join!(
            forwarded(&mut requests, walk.opening, feed),
            walk.named_recordings
                .resume(&walk.named, continuing, events),
        );
        walk.client.emit(Ok(RelayStage::Transcribing.into())).await;

        assert!(resumed.is_ok());
        assert_eq!(
            ended.expect("the recording ends on its second stream"),
            PushEnd::ClientStopped
        );
        assert_eq!(press.try_iter().collect::<Vec<_>>(), [vec![1], vec![2]]);
        assert_eq!(
            stages(&mut continued_events),
            [wire::RelayStage::Continued, wire::RelayStage::Transcribing],
            "the new stream hears the rest"
        );
        assert!(walk.events.try_recv().is_err());
    }

    /// A dead connection's stream can end with no error.
    #[tokio::test]
    async fn a_named_stream_that_ends_before_its_stop_is_continued() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(audio(&[1, 0])).await.unwrap();
        drop(first);
        let (second, continuing) = stream();
        second.send(audio(&[2, 0])).await.unwrap();
        second.send(stop()).await.unwrap();
        let (events, _continued) = mpsc::channel(EVENT_CAPACITY);
        let (feed, press) = std::sync::mpsc::sync_channel(8);
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);

        let (ended, resumed) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                forwarded(&mut requests, walk.opening, feed),
                walk.named_recordings
                    .resume(&walk.named, continuing, events),
            )
        })
        .await
        .expect("the second stream takes over");

        assert!(resumed.is_ok());
        assert_eq!(
            ended.expect("the recording ends on its second stream"),
            PushEnd::ClientStopped
        );
        assert_eq!(press.try_iter().collect::<Vec<_>>(), [vec![1], vec![2]]);
    }

    /// A stream taking over while the press still takes a chunk in would
    /// hear that chunk counted, and could get its own in ahead of it.
    #[tokio::test]
    async fn a_stream_takes_over_only_once_the_press_has_every_chunk_counted() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(audio(&[1, 0])).await.unwrap();
        first.send(audio(&[2, 0])).await.unwrap();
        let (second, continuing) = stream();
        second.send(audio(&[3, 0])).await.unwrap();
        second.send(stop()).await.unwrap();
        let (events, mut continued_events) = mpsc::channel(EVENT_CAPACITY);
        // Room for one chunk, so the second waits on the press.
        let (feed, press) = std::sync::mpsc::sync_channel(1);
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);
        let resuming = walk
            .named_recordings
            .resume(&walk.named, continuing, events);
        tokio::pin!(resuming);

        let (ended, ()) = tokio::join!(forwarded(&mut requests, walk.opening, feed), async {
            let early =
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut resuming).await;
            assert!(early.is_err(), "the press still takes the second chunk in");
            assert_eq!(press.recv().expect("the first chunk"), [1]);
            assert_eq!(press.recv().expect("the second chunk"), [2]);
            resuming.await.expect("the recording takes the stream");
        },);

        assert_eq!(
            ended.expect("the recording ends on its second stream"),
            PushEnd::ClientStopped
        );
        assert_eq!(press.try_iter().collect::<Vec<_>>(), [vec![3]]);
        let resumed = continued_events
            .try_recv()
            .expect("the stream hears first that it continues")
            .expect("an event");
        assert_eq!(resumed.taken_bytes, 4);
    }

    /// The connection can drop before any audio crossed it, and the phone
    /// still holds every chunk.
    #[tokio::test]
    async fn a_stream_that_failed_before_its_first_audio_is_continued_from_the_start() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(dropped()).await.unwrap();
        let (second, continuing) = stream();
        second.send(audio(&[1, 0])).await.unwrap();
        let (events, mut continued_events) = mpsc::channel(EVENT_CAPACITY);
        let shutdown = CancellationToken::new();
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);

        let (first_audio, resumed) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                relay::first_audio(&mut requests, walk.opening, &shutdown),
                walk.named_recordings
                    .resume(&walk.named, continuing, events),
            )
        })
        .await
        .expect("the recording takes the stream");

        let event = continued_events
            .try_recv()
            .expect("the stream hears first that it continues")
            .expect("an event");
        assert!(resumed.is_ok());
        assert_eq!(event.taken_bytes, 0);
        assert_eq!(first_audio.expect("the audio arrives"), Some(vec![1]));
    }

    fn cancel() -> Result<wire::RelayRequest, Status> {
        Ok(wire::RelayRequest {
            body: Some(wire::relay_request::Body::Cancel(wire::RelayCancel {})),
        })
    }

    /// Whether the press still takes the recording's audio.
    #[derive(Clone, Copy, PartialEq)]
    enum Press {
        Taking,
        /// The Mac ended the recording.
        Ended,
    }

    /// Runs a named recording's press from `sent` until the press sees its
    /// abort. What ended the pushing, and whether the press was aborted.
    async fn press_after(
        walk: &mut Walk,
        sent: Vec<Result<wire::RelayRequest, Status>>,
        press: Press,
    ) -> (Result<PushEnd, RelayError>, bool) {
        let (first, requests) = stream();
        for request in sent {
            first.send(request).await.unwrap();
        }
        let (feed, taking) = std::sync::mpsc::sync_channel(8);
        let _taking = (press == Press::Taking).then_some(taking);
        let abort = CancellationToken::new();
        let aborted = abort.clone();
        let (_capture_ended, capturing) = oneshot::channel();
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);
        let (stopped, pushed) = oneshot::channel();
        let (asked, asking) = oneshot::channel();
        let Followed { ended, .. } = tokio::time::timeout(
            WAIT,
            follow_press(
                &walk.client,
                capturing,
                async move { aborted.cancelled().await },
                pushed,
                push(&mut requests, walk.opening, feed, 0, stopped, asked),
                asking,
                &abort,
            ),
        )
        .await
        .expect("the press ends");
        drop(first);
        (ended, abort.is_cancelled())
    }

    /// A named recording whose stream sent `sent` and half-closed, as its
    /// press answers.
    async fn answered_after(
        walk: &mut Walk,
        sent: Vec<Result<wire::RelayRequest, Status>>,
    ) -> Followed<()> {
        let (first, requests) = stream();
        for request in sent {
            first.send(request).await.unwrap();
        }
        drop(first);
        let (feed, _taking) = std::sync::mpsc::sync_channel(8);
        let (_capture_ended, capturing) = oneshot::channel();
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);
        let (stopped, pushed) = oneshot::channel();
        let (asked, asking) = oneshot::channel();
        follow_press(
            &walk.client,
            capturing,
            std::future::ready(()),
            pushed,
            push(&mut requests, walk.opening, feed, 0, stopped, asked),
            asking,
            &CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn a_cancel_reaches_a_press_the_mac_ended() {
        let mut walk = walk().await;
        let sent = vec![audio(&[1, 0]), cancel()];

        let (ended, aborted) = press_after(&mut walk, sent, Press::Ended).await;

        assert!(matches!(ended, Ok(PushEnd::PressEnded)));
        assert!(aborted, "nothing more types");
    }

    #[tokio::test]
    async fn a_submit_ahead_of_completed_outlasts_the_half_close_after_it() {
        let mut walk = walk().await;
        let sent = vec![audio(&[1, 0]), stop(), Ok(submit())];

        let Followed { ended, early, .. } = answered_after(&mut walk, sent).await;

        assert!(matches!(ended, Ok(PushEnd::ClientStopped)));
        assert!(matches!(early, Ok(Some(AfterStop::Submit))));
    }

    #[tokio::test]
    async fn a_half_close_right_after_the_stop_is_no_lost_stream() {
        let mut walk = walk().await;

        let Followed { early, .. } = answered_after(&mut walk, vec![audio(&[1, 0]), stop()]).await;

        assert!(matches!(early, Ok(Some(AfterStop::Closed))));
        assert!(walk.client.listens()(), "its client hears COMPLETED");
    }

    #[tokio::test]
    async fn a_cancel_read_as_the_press_answers_is_kept_for_its_answer() {
        let mut walk = walk().await;
        let sent = vec![audio(&[1, 0]), stop(), Ok(submit()), cancel()];

        let Followed { early, .. } = answered_after(&mut walk, sent).await;

        assert!(matches!(early, Err(RelayError::ClientCancelled)));
    }

    /// The response side closes when the RPC ends, which the session can
    /// read before its request side fails.
    #[test]
    fn a_client_whose_stream_stopped_reading_does_not_listen() {
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let named = Client::continuable(events, CancellationToken::new(), CancellationToken::new());

        drop(receiver);

        assert!(!named.listens()());
    }

    #[tokio::test]
    async fn a_stream_that_took_over_before_the_first_audio_hears_no_recording() {
        let mut walk = walk().await;
        let (events, mut continued) = mpsc::channel(EVENT_CAPACITY);

        assert!(walk.client.listen_on(events));
        walk.client.emit_recording(QUIET).await;

        assert!(stages(&mut continued).is_empty());
        assert!(stages(&mut walk.events).is_empty());
    }

    #[tokio::test]
    async fn the_stream_that_started_a_recording_hears_recording() {
        let mut walk = walk().await;

        walk.client.emit_recording(QUIET).await;

        assert_eq!(stages(&mut walk.events), [wire::RelayStage::Recording]);
    }

    #[tokio::test]
    async fn a_named_stream_that_ends_before_its_stop_failed_even_once_settled() {
        let mut walk = walk().await;
        walk.client.settle();
        let (first, requests) = stream();
        drop(first);
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);

        let ended = requests.next().await;

        assert!(matches!(ended, Some(Err(status)) if relay::is_lost(&status)));
    }

    #[tokio::test]
    async fn a_phone_holds_only_so_many_recordings_open() {
        let named_recordings = Arc::<NamedRecordings<Requests>>::default();
        let open = |phone: u8, recording: RecordingId| {
            named_recordings.open((Some([phone; 32]), recording), CancellationToken::new())
        };
        let mut held = Vec::new();
        for name in 0..MAX_LAN_STREAMS as u8 {
            held.push(open(7, opened(&[name]).await.1));
        }

        let one_more = open(7, opened(b"one more").await.1);
        let another_phone = open(8, opened(b"one more").await.1);

        assert!(held.iter().all(Result::is_ok));
        assert!(matches!(one_more, Err(RelayError::TooManyRecordings)));
        assert!(another_phone.is_ok());
    }

    #[tokio::test]
    async fn a_cancel_during_the_recording_cancels_the_press() {
        let mut walk = walk().await;

        let (ended, aborted) =
            press_after(&mut walk, vec![audio(&[1, 0]), cancel()], Press::Taking).await;
        let (_second, continuing) = stream();
        let (events, _continued) = mpsc::channel(EVENT_CAPACITY);
        let late = walk
            .named_recordings
            .resume(&walk.named, continuing, events)
            .await;

        assert!(matches!(ended, Err(RelayError::ClientCancelled)));
        assert!(aborted, "nothing more types");
        assert!(matches!(late, Err(RelayError::RecordingOver)));
    }

    #[tokio::test]
    async fn a_cancel_after_the_stop_cancels_the_press_as_it_transcribes() {
        let mut walk = walk().await;

        let sent = vec![audio(&[1, 0]), stop(), cancel()];

        let (ended, aborted) = press_after(&mut walk, sent, Press::Taking).await;

        assert!(matches!(ended, Ok(PushEnd::ClientStopped)));
        assert!(aborted, "nothing more types");
    }

    #[tokio::test]
    async fn a_malformed_message_ends_a_named_recording_rather_than_waiting() {
        let mut walk = walk().await;

        let oversized = Err(Status::out_of_range("a message over the size limit"));
        let sent = vec![audio(&[1, 0]), oversized];

        let (ended, aborted) = press_after(&mut walk, sent, Press::Taking).await;

        assert!(matches!(ended, Err(RelayError::ClientStream(_))));
        assert!(aborted, "nothing more types");
    }

    #[tokio::test]
    async fn only_the_phone_that_started_a_recording_continues_it() {
        let walk = walk().await;
        let (_other, continuing) = stream();
        let (events, _continued) = mpsc::channel(EVENT_CAPACITY);
        let other_phone = (Some([8; 32]), walk.named.1.clone());

        let resumed = walk
            .named_recordings
            .resume(&other_phone, continuing, events)
            .await;
        let again = walk
            .named_recordings
            .open(walk.named.clone(), CancellationToken::new());

        assert!(matches!(resumed, Err(RelayError::RecordingOver)));
        assert!(matches!(again, Err(RelayError::RecordingIdInUse)));
    }

    #[tokio::test]
    async fn a_recording_that_ended_frees_its_name() {
        let mut walk = walk().await;

        drop(walk.continuations.take());

        let again = walk
            .named_recordings
            .open(walk.named.clone(), CancellationToken::new());
        assert!(again.is_ok());
    }

    #[test]
    fn a_client_listens_until_its_stream_is_gone_for_good() {
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let named = Client::continuable(events, CancellationToken::new(), CancellationToken::new());
        let (events, unnamed_receiver) = mpsc::channel(EVENT_CAPACITY);
        let unnamed = Client::new(events, CancellationToken::new(), CancellationToken::new());
        drop(unnamed_receiver);
        let abort = CancellationToken::new();

        assert!(!unnamed.listens()());
        assert!(named.listens()());
        named.lose(&abort);
        assert!(!named.listens()());
        assert!(!named.cancel().is_cancelled(), "the press goes on");
        assert!(!abort.is_cancelled());
        drop(receiver);
    }

    /// No stream continues an unnamed recording, so no cancel could reach it
    /// once its stream is gone.
    #[test]
    fn an_unnamed_recording_is_cancelled_with_its_rpc_or_its_stream() {
        let (cancelled, receiver) = client();
        let (lost, _receiver) = client();
        let abort = CancellationToken::new();

        drop(receiver);
        lost.lose(&abort);

        assert!(cancelled.cancel().is_cancelled());
        assert!(abort.is_cancelled());
    }

    #[test]
    fn revoking_a_phone_cancels_its_recording() {
        let (events, _receiver) = mpsc::channel(EVENT_CAPACITY);
        let revoked = CancellationToken::new();
        let client = Client::continuable(events, revoked.clone(), CancellationToken::new());

        revoked.cancel();

        assert!(client.cancel().is_cancelled());
    }

    #[tokio::test]
    async fn a_return_asked_for_early_is_withheld_once_the_client_is_gone() {
        let (return_offer, pressed) = counted_return(|| {});
        let (client, _receiver) = client();
        client.lose(&CancellationToken::new());
        let mut requests = tokio_stream::empty();

        let answered =
            submit_on_reply(return_offer, true, &Gate::new(), &client, &mut requests).await;

        assert!(matches!(answered, Some(Err(_))));
        assert_eq!(pressed.load(Ordering::SeqCst), 0);
    }

    /// A Return offer that counts its presses, as the Mac's delivery runs
    /// it: refused once `cancel` fires at its last check.
    fn counted_return(
        before_the_key: impl Fn() + Send + 'static,
    ) -> (ReturnOffer, Arc<AtomicUsize>) {
        let pressed = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&pressed);
        let return_offer = testing::return_offer(None, move |_, cancel| {
            before_the_key();
            if cancel.is_cancelled() {
                return Err(aria_platform::delivery::DeliveryError::Cancelled);
            }
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        (return_offer, pressed)
    }

    #[test]
    fn a_client_that_is_gone_gets_no_return() {
        let (return_offer, pressed) = counted_return(|| {});

        let after = ReturnPolicy::Offer
            .after_text(
                Some(return_offer),
                Some(FeedEnd::Ended),
                || false,
                &CancelToken::new(),
            )
            .expect("nothing fails");

        assert!(matches!(after, AfterText::Nothing));
        assert_eq!(pressed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_recording_whose_audio_stalled_gets_no_return() {
        let (return_offer, pressed) = counted_return(|| {});

        let after = ReturnPolicy::Press
            .after_text(
                Some(return_offer),
                Some(FeedEnd::Stalled),
                || true,
                &CancelToken::new(),
            )
            .expect("nothing fails");

        assert!(matches!(after, AfterText::Nothing));
        assert_eq!(pressed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_client_gone_by_the_last_check_before_the_key_gets_no_return() {
        let listening = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let leaves = Arc::clone(&listening);
        // The client goes while the press checks focus.
        let (return_offer, pressed) = counted_return(move || leaves.store(false, Ordering::SeqCst));

        let after = ReturnPolicy::Press
            .after_text(
                Some(return_offer),
                Some(FeedEnd::Ended),
                move || listening.load(Ordering::SeqCst),
                &CancelToken::new(),
            )
            .expect("a withheld Return is no failure");

        assert!(matches!(after, AfterText::Nothing));
        assert_eq!(pressed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_refused_automatic_return_fails_a_recording_only_when_its_text_is_in_doubt() {
        let after = |refusal: DeliveryError, cancelled: bool| {
            let cancel = CancelToken::new();
            if cancelled {
                cancel.cancel();
            }
            ReturnPolicy::Press.after_text(
                Some(testing::return_offer(None, |_, _| Err(refusal))),
                Some(FeedEnd::Ended),
                || true,
                &cancel,
            )
        };

        assert!(matches!(
            after(DeliveryError::SubmissionUnverified, false),
            Ok(AfterText::Nothing)
        ));
        assert!(matches!(
            after(DeliveryError::SubmissionUnverified, true),
            Err(DictationError::Cancelled)
        ));
        assert!(matches!(
            after(DeliveryError::TargetUnverified, false),
            Err(DictationError::DeliveryTargetChanged)
        ));
    }

    /// The Mac ended the recording and the phone left before it said its
    /// stop. The text still types, with no Return.
    #[tokio::test]
    async fn a_client_that_leaves_once_the_mac_ended_its_recording_still_gets_its_text_typed() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(audio(&[1, 0])).await.unwrap();
        let (feed, _press) = std::sync::mpsc::sync_channel(8);
        let (capture_ended, capturing) = oneshot::channel();
        capture_ended.send(()).expect("the session listens");
        let abort = CancellationToken::new();
        let delivering = walk.client.cancel_with(&abort);
        let (left, has_left) = oneshot::channel::<()>();
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);
        let leaving = async {
            // Once the phone heard the recording end.
            while walk
                .events
                .recv()
                .await
                .expect("an event")
                .expect("a stage")
                .stage()
                != wire::RelayStage::Transcribing
            {}
            first.send(dropped()).await.unwrap();
            left.send(()).expect("the press waits");
        };

        let (stopped, pushed) = oneshot::channel();
        let (asked, asking) = oneshot::channel();
        let (Followed { ended, .. }, ()) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                follow_press(
                    &walk.client,
                    capturing,
                    async move {
                        let _ = has_left.await;
                    },
                    pushed,
                    push(&mut requests, walk.opening, feed, 0, stopped, asked),
                    asking,
                    &abort,
                ),
                leaving,
            )
        })
        .await
        .expect("the press ends");
        let (_second, continuing) = stream();
        let (events, _continued) = mpsc::channel(EVENT_CAPACITY);
        let late = walk
            .named_recordings
            .resume(&walk.named, continuing, events)
            .await;

        assert!(matches!(ended, Err(RelayError::ClientStream(_))));
        assert!(!delivering.is_cancelled(), "the text types");
        assert!(!walk.client.listens()(), "so no Return follows it");
        assert!(matches!(late, Err(RelayError::RecordingOver)));
    }

    /// A phone that never comes back leaves what the Mac heard, which still
    /// types.
    #[tokio::test]
    async fn a_recording_that_ends_while_its_stream_is_gone_types_what_it_heard() {
        let mut walk = walk().await;
        let (first, requests) = stream();
        first.send(dropped()).await.unwrap();
        let (feed, _press) = std::sync::mpsc::sync_channel(8);
        let (capture_ended, capturing) = oneshot::channel();
        let abort = CancellationToken::new();
        let delivering = walk.client.cancel_with(&abort);
        let (typed, has_typed) = oneshot::channel::<()>();
        let mut requests = requests_of(requests, &mut walk.continuations, &walk.client);
        let ending = async {
            // Once the recording waits for a stream.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            capture_ended.send(()).expect("the session listens");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            typed.send(()).expect("the press waits");
        };

        let (stopped, pushed) = oneshot::channel();
        let (asked, asking) = oneshot::channel();
        let (Followed { ended, .. }, ()) = tokio::time::timeout(WAIT, async {
            tokio::join!(
                follow_press(
                    &walk.client,
                    capturing,
                    async move {
                        let _ = has_typed.await;
                    },
                    pushed,
                    push(&mut requests, walk.opening, feed, 0, stopped, asked),
                    asking,
                    &abort,
                ),
                ending,
            )
        })
        .await
        .expect("the press ends");

        assert!(matches!(ended, Err(RelayError::ClientStream(_))));
        assert!(!delivering.is_cancelled(), "the text types");
        assert!(!walk.client.listens()(), "with no Return");
        assert!(
            walk.events.try_recv().is_err(),
            "nobody is there to hear it"
        );
    }
}
