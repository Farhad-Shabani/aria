//! `RelayService.Push`: a recording taken one request at a time. Its
//! requests feed one stream into the same session a `Relay` stream drives,
//! and each is answered from what that session said so far.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic::{Status, Streaming};

use crate::daemon::relay::{self, Opening, RecordingId, RelayError};
use crate::ipc::wire;

use super::{
    Client, EVENT_CAPACITY, Named, NamedRecordings, PUSH_METHOD, PushAdmission, RelayRpc, Session,
};

const KEPT_FOR: Duration = Duration::from_secs(5 * 60);
const KEPT_PER_DEVICE: usize = 16;

impl RelayRpc {
    pub(super) async fn take_push(
        &self,
        device: Option<[u8; 32]>,
        mut request: wire::RelayPushRequest,
    ) -> Result<Vec<wire::RelayEvent>, Status> {
        let action = wire::RelayPushAction::try_from(request.action)
            .map_err(|_| refused(RelayError::UnknownAction))?;
        let recording =
            RecordingId::accept(std::mem::take(&mut request.recording_id)).map_err(refused)?;
        let named = (device, recording);
        let recording = match self
            .named_recordings
            .pushed(&named, action)
            .map_err(refused)?
        {
            Some(recording) => recording,
            None if request.index == 0 => self.start_push(named, &request)?,
            None => return Err(refused(RelayError::RecordingOver)),
        };
        recording.take(request.index, request.audio, action).await
    }

    fn start_push(
        &self,
        named: Named,
        first: &wire::RelayPushRequest,
    ) -> Result<Arc<PushRecording>, Status> {
        let opening = Opening::accept(wire::RelayStart {
            format: first.format,
            device: first.device,
            recording_id: None,
        })
        .map_err(refused)?;
        let (settings, return_policy) = self.session_settings(PUSH_METHOD)?;
        let revoked = self.revocation(named.0.as_ref())?;
        // The session reads one request's messages before the next arrives.
        let (requests, fed) = mpsc::channel(1);
        let recording = Arc::new(PushRecording::new(requests));
        let held = self
            .named_recordings
            .hold_pushed(named.clone(), &recording)
            .map_err(refused)?;
        if let PushAdmission::Existing(held) = held {
            return Ok(held);
        }
        let (events, heard) = mpsc::channel(EVENT_CAPACITY);
        let session = Session {
            client: Client::pushed(
                events,
                recording.cancelled.clone(),
                revoked,
                self.shutdown.clone(),
            ),
            microphone: Arc::clone(&self.microphone),
            dictation: Arc::clone(&self.dictation),
            opening,
            return_policy,
            settings,
            continuations: None,
        };
        let requests = PushedRequests {
            requests: fed,
            current: None,
            progress: recording.progress.clone(),
        };
        tokio::spawn(run(
            session,
            requests,
            heard,
            Arc::clone(&recording),
            Arc::clone(&self.named_recordings),
            named,
        ));
        Ok(recording)
    }
}

fn refused(error: RelayError) -> Status {
    relay::redacted(super::super::failed(PUSH_METHOD, &error))
}

/// Runs a pushed recording's session and keeps what it says, for
/// [`KEPT_FOR`] after: the Mac can end it before the client's STOP, and a
/// client whose answer went missing asks again.
async fn run(
    session: Session<PushedRequests>,
    requests: PushedRequests,
    mut events: mpsc::Receiver<Result<wire::RelayEvent, Status>>,
    recording: Arc<PushRecording>,
    named_recordings: Arc<NamedRecordings<Streaming<wire::RelayRequest>>>,
    named: Named,
) {
    let running = session.run(requests);
    tokio::pin!(running);
    loop {
        tokio::select! {
            Some(event) = events.recv() => recording.hear(event),
            () = &mut running => break,
        }
    }
    // The session queued every event before it ended.
    while let Ok(event) = events.try_recv() {
        recording.hear(event);
    }
    recording
        .progress
        .send_modify(|progress| progress.is_over = true);
    named_recordings.keep_over(named);
}

/// Pushed recordings that ended, oldest first, each kept [`KEPT_FOR`].
/// Each device keeps at most [`KEPT_PER_DEVICE`], so a new one pushes out its
/// oldest.
#[derive(Default)]
pub(super) struct EndedRecordings {
    kept: VecDeque<Kept>,
    expiry: Option<tokio::task::JoinHandle<()>>,
}

pub(super) enum Retained {
    Cancelled,
    Finished(Arc<PushRecording>),
}

struct Kept {
    named: Named,
    recording: Retained,
    until: Instant,
}

impl EndedRecordings {
    pub(super) fn get(&mut self, named: &Named) -> Option<&Retained> {
        self.forget_expired();
        self.kept
            .iter()
            .find(|kept| kept.named == *named)
            .map(|kept| &kept.recording)
    }

    pub(super) fn keep<S: Send + 'static>(
        &mut self,
        owner: &Arc<NamedRecordings<S>>,
        named: Named,
        recording: Retained,
    ) {
        self.forget_expired();
        let is_same_device = |kept: &Kept| kept.named.0 == named.0;
        if self.kept.iter().filter(|kept| is_same_device(kept)).count() >= KEPT_PER_DEVICE
            && let Some(oldest) = self.kept.iter().position(is_same_device)
        {
            self.kept.remove(oldest);
        }
        let mut until = Instant::now() + KEPT_FOR;
        self.kept.push_back(Kept {
            named,
            recording,
            until,
        });
        // Deadlines only move later, so one sleeper covers every device,
        // even when an entry is evicted before its deadline.
        if self.expiry.is_none() {
            let owner = Arc::downgrade(owner);
            self.expiry = Some(tokio::spawn(async move {
                loop {
                    tokio::time::sleep_until(until).await;
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    let mut recordings = owner.recordings();
                    let ended = &mut recordings.ended;
                    ended.forget_expired();
                    let Some(next) = ended.kept.front() else {
                        ended.expiry = None;
                        return;
                    };
                    until = next.until;
                }
            }));
        }
    }

    fn forget_expired(&mut self) {
        let now = Instant::now();
        while self.kept.front().is_some_and(|kept| kept.until <= now) {
            self.kept.pop_front();
        }
    }
}

impl Drop for EndedRecordings {
    fn drop(&mut self) {
        if let Some(expiry) = self.expiry.take() {
            expiry.abort();
        }
    }
}

pub(super) struct PushRecording {
    /// Held while a request is fed, so the recording takes its requests in
    /// order.
    feeding: tokio::sync::Mutex<Feeding>,
    progress: watch::Sender<Progress>,
    cancelled: CancellationToken,
}

struct Feeding {
    requests: mpsc::Sender<Vec<wire::RelayRequest>>,
    /// How many requests fed the session messages.
    fed: u64,
    last: Option<Last>,
}

#[derive(Clone, Copy)]
struct Last {
    index: u32,
    action: wire::RelayPushAction,
    awaited: Awaited,
}

#[derive(Default)]
struct Progress {
    events: Vec<wire::RelayEvent>,
    failure: Option<Status>,
    /// How many requests' messages the session read through.
    read: u64,
    is_over: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Awaited {
    Nothing,
    Recording,
    Read(u64),
    Result,
    OfferTaken,
    Over,
}

impl PushRecording {
    fn new(requests: mpsc::Sender<Vec<wire::RelayRequest>>) -> Self {
        Self {
            feeding: tokio::sync::Mutex::new(Feeding {
                requests,
                fed: 0,
                last: None,
            }),
            progress: watch::Sender::new(Progress::default()),
            cancelled: CancellationToken::new(),
        }
    }

    async fn take(
        &self,
        index: u32,
        audio: Vec<u8>,
        action: wire::RelayPushAction,
    ) -> Result<Vec<wire::RelayEvent>, Status> {
        // The stream wakes a waiting reader, but the Return worker no
        // longer reads it once it has taken SUBMIT.
        if action == wire::RelayPushAction::Cancel {
            self.cancelled.cancel();
        }
        // Free during the wait, so a CANCEL reaches a recording whose STOP
        // still waits for its text.
        let awaited = self.feeding.lock().await.take(index, audio, action).await?;
        let mut progress = self.progress.subscribe();
        let answered = progress
            .wait_for(|progress| awaited.is_answered(progress))
            .await
            .expect("the recording holds its progress");
        answer(&answered, awaited)
    }

    fn hear(&self, event: Result<wire::RelayEvent, Status>) {
        self.progress.send_modify(|progress| match event {
            Ok(event) => progress.events.push(event),
            Err(failure) => progress.failure = Some(failure),
        });
    }
}

impl Feeding {
    async fn take(
        &mut self,
        index: u32,
        audio: Vec<u8>,
        action: wire::RelayPushAction,
    ) -> Result<Awaited, Status> {
        let next = self.last.map_or(Some(0), |last| last.index.checked_add(1));
        match self.last {
            _ if action == wire::RelayPushAction::Cancel => {}
            Some(last) if last.index == index && last.action == action => return Ok(last.awaited),
            Some(last) if last.index == index => return Err(refused(RelayError::ChangedRepeat)),
            _ if next == Some(index) => {}
            _ => return Err(refused(RelayError::UnexpectedIndex)),
        }
        let fed = self.feed(messages(audio, action)).await;
        let awaited = match action {
            wire::RelayPushAction::Stop => Awaited::Result,
            wire::RelayPushAction::Submit => Awaited::OfferTaken,
            // Nothing follows it, so it leaves the index where it was.
            wire::RelayPushAction::Cancel => return Ok(Awaited::Over),
            wire::RelayPushAction::Unspecified if index == 0 => Awaited::Recording,
            wire::RelayPushAction::Unspecified => fed.map_or(Awaited::Nothing, Awaited::Read),
        };
        self.last = Some(Last {
            index,
            action,
            awaited,
        });
        Ok(awaited)
    }

    async fn feed(&mut self, messages: Vec<wire::RelayRequest>) -> Option<u64> {
        if messages.is_empty() {
            return None;
        }
        let permit = self.requests.reserve().await.ok()?;
        self.fed += 1;
        permit.send(messages);
        Some(self.fed)
    }
}

/// A CANCEL drops any audio because nothing more of the recording types.
fn messages(audio: Vec<u8>, action: wire::RelayPushAction) -> Vec<wire::RelayRequest> {
    use wire::relay_request::Body;
    let audio = (!audio.is_empty()).then_some(Body::Audio(wire::RelayAudio { chunk: audio }));
    let (audio, action) = match action {
        wire::RelayPushAction::Unspecified => (audio, None),
        wire::RelayPushAction::Stop => (audio, Some(Body::Stop(wire::RelayStop {}))),
        wire::RelayPushAction::Submit => (audio, Some(Body::Submit(wire::RelaySubmit {}))),
        wire::RelayPushAction::Cancel => (None, Some(Body::Cancel(wire::RelayCancel {}))),
    };
    audio
        .into_iter()
        .chain(action)
        .map(|body| wire::RelayRequest { body: Some(body) })
        .collect()
}

impl Awaited {
    fn is_answered(self, progress: &Progress) -> bool {
        if progress.failure.is_some() || progress.is_over {
            return true;
        }
        match self {
            Self::Nothing => true,
            Self::Recording => progress.has(wire::RelayStage::Recording),
            Self::Read(fed) => progress.read >= fed,
            Self::Result => {
                progress.has(wire::RelayStage::Completed)
                    || progress.has(wire::RelayStage::NoSpeech)
            }
            Self::OfferTaken => progress.has(wire::RelayStage::OfferTaken),
            Self::Over => false,
        }
    }
}

impl Progress {
    fn has(&self, stage: wire::RelayStage) -> bool {
        self.events.iter().any(|event| event.stage() == stage)
    }
}

fn answer(progress: &Progress, awaited: Awaited) -> Result<Vec<wire::RelayEvent>, Status> {
    if let Some(failure) = &progress.failure {
        return Err(failure.clone());
    }
    let is_taken = progress.has(wire::RelayStage::OfferTaken);
    if awaited == Awaited::OfferTaken && !is_taken {
        return Err(refused(RelayError::RecordingOver));
    }
    let mut events = progress.events.clone();
    if progress.is_over && !is_taken {
        for event in &mut events {
            event.return_offer = None;
        }
    }
    tracing::debug!(method = PUSH_METHOD, status = "ok", "request served");
    Ok(events)
}

/// The session polls for the next message only once it finishes the
/// previous one, so exhausting a request's batch marks it read.
struct PushedRequests {
    requests: mpsc::Receiver<Vec<wire::RelayRequest>>,
    current: Option<std::vec::IntoIter<wire::RelayRequest>>,
    progress: watch::Sender<Progress>,
}

impl Stream for PushedRequests {
    type Item = Result<wire::RelayRequest, Status>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = &mut *self;
        loop {
            if let Some(current) = &mut this.current {
                if let Some(message) = current.next() {
                    return Poll::Ready(Some(Ok(message)));
                }
                this.current = None;
                this.progress.send_modify(|progress| progress.read += 1);
            }
            match std::task::ready!(this.requests.poll_recv(cx)) {
                Some(messages) => this.current = Some(messages.into_iter()),
                None => return Poll::Ready(None),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use aria_kit::audio::{PushedCapture, RecordingMode, RecordingReader, StopSignal};
    use aria_kit::cancel::CancelToken;
    use aria_platform::delivery::DeliveryError;
    use aria_settings::rpc::RpcErrorCode;
    use aria_voice::dictation::{
        Cleanup, Delivered, DeliveryOutcome, DictationError, DictationEventEmitter,
        DictationExecutor, DictationResult, DictationSettings, Executed, ExecutionControl,
        PressAudio, ReturnOffer, Transcribed, testing,
    };
    use aria_voice::microphone::Gate;
    use aria_voice::stt::Language;
    use futures_util::FutureExt;
    use tokio_stream::StreamExt;
    use wire::RelayPushAction::{Cancel, Stop, Submit, Unspecified as Audio};
    use wire::RelayStage::{Completed, OfferTaken, Recording, Transcribing};

    use super::super::MAX_LAN_STREAMS;

    use super::*;
    use crate::daemon::chat::ChatHandle;
    use crate::daemon::dictation::DictationRuntime;
    use crate::daemon::testing::code;

    #[derive(Default)]
    struct Counting {
        return_offer: Mutex<Option<ReturnOffer>>,
        transcribing: Option<Mutex<std::sync::mpsc::Receiver<()>>>,
    }

    impl DictationExecutor for Counting {
        fn execute(
            &self,
            _: DictationSettings,
            audio: PressAudio,
            _: &Arc<ExecutionControl>,
            _: &DictationEventEmitter,
        ) -> Result<Executed, DictationError> {
            let PressAudio::Pushed(feed) = audio else {
                panic!("the watch pushes its audio");
            };
            let capture = PushedCapture::new(Duration::from_secs(601), testing::Loud);
            let mut recording = capture
                .start(RecordingMode::UntilStopped, feed, StopSignal::never())
                .expect("the capture starts");
            recording.fill().expect("the capture ends");
            if let Some(transcribing) = &self.transcribing {
                // A test that gave up drops its end, which ends the wait.
                transcribing.lock().unwrap().recv().ok();
            }
            Ok(Executed {
                result: DictationResult {
                    text: recording.samples().len().to_string(),
                    own_voice: false,
                },
                return_offer: self.return_offer.lock().unwrap().take(),
                delivered: Some(Delivered {
                    outcome: DeliveryOutcome::Inserted,
                    words: None,
                }),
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
            panic!("these tests only press");
        }
    }

    const WAIT: Duration = Duration::from_secs(10);
    const NAME: &[u8] = b"wrist";

    struct Mac {
        rpc: RelayRpc,
        _directory: tempfile::TempDir,
    }

    impl Mac {
        fn start(settings_file: &str) -> Self {
            Self::with(settings_file, Counting::default())
        }

        fn offering(offer: ReturnOffer) -> Self {
            Self::with(
                "",
                Counting {
                    return_offer: Mutex::new(Some(offer)),
                    ..Counting::default()
                },
            )
        }

        fn with(settings_file: &str, executor: Counting) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("settings.toml");
            std::fs::write(&path, settings_file).unwrap();
            let settings = Arc::new(aria_settings::SettingsStore::open(path).unwrap());
            let mut dictation = DictationRuntime::detached(settings);
            dictation.execute_pushed_with(Box::new(executor));
            let pairing =
                relay::load_pairing(&directory.path().join("pairing.json"), "Aria (test)").unwrap();
            let rpc = RelayRpc::new(
                Arc::new(dictation),
                ChatHandle::detached(),
                Gate::new(),
                pairing.phones,
                CancellationToken::new(),
            );
            Self {
                rpc,
                _directory: directory,
            }
        }

        async fn push(
            &self,
            index: u32,
            audio: &[u8],
            action: wire::RelayPushAction,
        ) -> Result<Vec<wire::RelayEvent>, Status> {
            self.push_to(NAME, index, audio, action).await
        }

        async fn push_to(
            &self,
            name: &[u8],
            index: u32,
            audio: &[u8],
            action: wire::RelayPushAction,
        ) -> Result<Vec<wire::RelayEvent>, Status> {
            let request = wire::RelayPushRequest {
                recording_id: name.to_vec(),
                index,
                format: wire::AudioFormat::PcmS16le as i32,
                audio: audio.to_vec(),
                action: action as i32,
                ..Default::default()
            };
            tokio::time::timeout(WAIT, self.rpc.take_push(None, request))
                .await
                .expect("the request is answered")
        }

        async fn record(&self, name: &[u8]) {
            self.push_to(name, 0, &[1, 0], Audio)
                .await
                .expect("recording");
            self.push_to(name, 1, &[], Stop).await.expect("completed");
            self.wait_until(name, |progress| progress.is_over).await;
        }

        fn held(&self, name: &[u8]) -> Arc<PushRecording> {
            let named = (None, RecordingId::accept(name.to_vec()).unwrap());
            self.rpc
                .named_recordings
                .recordings()
                .pushed(&named)
                .unwrap()
                .expect("held")
        }

        async fn wait_until(&self, name: &[u8], said: impl FnMut(&Progress) -> bool) {
            let mut progress = self.held(name).progress.subscribe();
            tokio::time::timeout(WAIT, progress.wait_for(said))
                .await
                .expect("the session says it")
                .map(drop)
                .expect("the recording holds its progress");
        }
    }

    fn stages(events: &[wire::RelayEvent]) -> Vec<wire::RelayStage> {
        events.iter().map(wire::RelayEvent::stage).collect()
    }

    fn text(events: &[wire::RelayEvent]) -> &str {
        &events.last().expect("an event").text
    }

    #[tokio::test]
    async fn a_batch_is_acknowledged_once_only_after_its_last_message() {
        let (sender, requests) = mpsc::channel(1);
        let mut stream = PushedRequests {
            requests,
            current: None,
            progress: watch::Sender::new(Progress::default()),
        };
        sender.send(messages(vec![1, 0], Stop)).await.unwrap();
        stream.next().await.unwrap().unwrap();
        stream.next().await.unwrap().unwrap();
        assert_eq!(stream.progress.borrow().read, 0);
        for _ in 0..2 {
            assert!(stream.next().now_or_never().is_none());
            assert_eq!(stream.progress.borrow().read, 1);
        }
        sender.send(messages(vec![2, 0], Audio)).await.unwrap();
        drop(sender);
        stream.next().await.unwrap().unwrap();
        assert!(stream.next().await.is_none());
        assert_eq!(stream.progress.borrow().read, 2);
    }

    #[tokio::test]
    async fn an_unknown_action_neither_opens_a_recording_nor_consumes_an_index() {
        let mac = Mac::start("");
        for index in [0, 1] {
            let request = wire::RelayPushRequest {
                recording_id: NAME.to_vec(),
                index,
                format: wire::AudioFormat::PcmS16le as i32,
                audio: vec![1, 0],
                action: 99,
                ..Default::default()
            };
            let error = mac
                .rpc
                .take_push(None, request)
                .await
                .expect_err("invalid action");
            assert_eq!(code(&error), RpcErrorCode::InvalidRequest);
            if index == 0 {
                assert!(mac.rpc.named_recordings.recordings().held.is_empty());
                mac.push(0, &[1, 0], Audio).await.expect("recording");
            }
        }
        let stopped = mac.push(1, &[], Stop).await.expect("completed");
        assert_eq!(text(&stopped), "1");
    }

    #[tokio::test]
    async fn a_cancel_that_arrives_first_bars_a_late_or_racing_opening() {
        let mac = Mac::start("");
        for index in [0, 1] {
            let name = &[index as u8];
            let cancelled = mac.push_to(name, index, &[], Cancel).await.unwrap_err();
            assert_eq!(code(&cancelled), RpcErrorCode::Cancelled);
            let late = mac.push_to(name, 0, &[1, 0], Audio).await.unwrap_err();
            assert_eq!(code(&late), RpcErrorCode::Cancelled);

            // Request zero already looked up the name before CANCEL arrived.
            let named = (None, RecordingId::accept(name.to_vec()).unwrap());
            let first = wire::RelayPushRequest {
                format: wire::AudioFormat::PcmS16le as i32,
                ..Default::default()
            };
            let Err(racing) = mac.rpc.start_push(named, &first) else {
                panic!("the cancelled name was admitted");
            };
            assert_eq!(code(&racing), RpcErrorCode::Cancelled);
            assert!(mac.rpc.named_recordings.recordings().held.is_empty());
        }
    }

    #[tokio::test]
    async fn a_pushed_recording_completes_with_the_audio_of_every_request() {
        let mac = Mac::start("");

        let first = mac.push(0, &[1, 0, 2, 0], Audio).await.expect("recording");
        let second = mac.push(1, &[3, 0], Audio).await.expect("taken");
        let stopped = mac.push(2, &[], Stop).await.expect("completed");

        assert_eq!(stages(&first), [Recording]);
        assert_eq!(stages(&second), [Recording]);
        assert_eq!(stages(&stopped), [Recording, Transcribing, Completed]);
        assert_eq!(text(&stopped), "3");
    }

    #[tokio::test]
    async fn a_repeated_request_is_answered_again_without_its_audio_twice() {
        let mac = Mac::start("");
        mac.push(0, &[1, 0], Audio).await.expect("recording");

        let taken = mac.push(1, &[2, 0], Audio).await.expect("taken");
        let again = mac.push(1, &[2, 0], Audio).await.expect("answered again");
        let stopped = mac.push(2, &[], Stop).await.expect("completed");

        assert_eq!(again, taken);
        assert_eq!(text(&stopped), "2");
    }

    #[tokio::test]
    async fn a_skipped_index_is_refused_and_the_recording_goes_on() {
        let mac = Mac::start("");
        mac.push(0, &[1, 0], Audio).await.expect("recording");

        let skipped = mac.push(2, &[2, 0], Audio).await.expect_err("refused");
        let stopped = mac.push(1, &[], Stop).await.expect("completed");

        assert_eq!(code(&skipped), RpcErrorCode::InvalidRequest);
        assert_eq!(text(&stopped), "1");
    }

    #[tokio::test]
    async fn a_submit_before_the_stop_fails_the_recording() {
        let mac = Mac::start("");
        mac.push(0, &[1, 0], Audio).await.expect("recording");

        let early = mac.push(1, &[], Submit).await.expect_err("refused");
        let later = mac.push(2, &[], Stop).await.expect_err("failed");

        assert_eq!(code(&early), RpcErrorCode::InvalidRequest);
        assert_eq!(code(&later), RpcErrorCode::InvalidRequest);
    }

    #[tokio::test]
    async fn a_gap_in_requests_ends_the_recording_with_what_was_heard() {
        let mac = Mac::start("[dictation]\nauto_stop_ms = 3000\n");
        mac.push(0, &[1, 0, 2, 0], Audio).await.expect("recording");

        mac.wait_until(NAME, |progress| progress.has(Completed))
            .await;
        let stopped = mac.push(1, &[], Stop).await.expect("the stop is taken");

        assert_eq!(stages(&stopped), [Recording, Transcribing, Completed]);
        assert_eq!(text(&stopped), "2");
    }

    #[tokio::test]
    async fn a_result_is_kept_five_minutes_after_its_recording_ends() {
        let mac = Mac::start("");
        mac.record(NAME).await;
        let recording = Arc::downgrade(&mac.held(NAME));
        tokio::time::pause();

        tokio::time::sleep(Duration::from_secs(30)).await;
        let kept = mac.push(1, &[], Stop).await.expect("answered again");
        tokio::time::sleep(KEPT_FOR).await;
        assert!(
            recording.upgrade().is_none(),
            "the idle Mac released the text"
        );
        let forgotten = mac.push(1, &[], Stop).await.expect_err("forgotten");

        assert_eq!(text(&kept), "1");
        assert_eq!(code(&forgotten), RpcErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn cancellations_before_request_zero_are_bounded_and_do_not_keep_the_service_alive() {
        let mac = Mac::start("");
        let named_recordings = Arc::downgrade(&mac.rpc.named_recordings);
        for name in 0..=KEPT_PER_DEVICE as u8 {
            let cancelled = mac.push_to(&[name], 1, &[], Cancel).await.unwrap_err();
            assert_eq!(code(&cancelled), RpcErrorCode::Cancelled);
        }
        tokio::task::yield_now().await;
        {
            let recordings = mac.rpc.named_recordings.recordings();
            assert_eq!(recordings.ended.kept.len(), KEPT_PER_DEVICE);
            assert!(recordings.held.is_empty());
        }
        drop(mac);
        assert!(named_recordings.upgrade().is_none());
    }

    #[tokio::test]
    async fn recordings_that_are_over_leave_room_for_new_ones() {
        let mac = Mac::start("");
        for name in 0..MAX_LAN_STREAMS as u8 {
            mac.record(&[name]).await;
        }

        let next = mac.push(0, &[1, 0], Audio).await.expect("recording");

        assert_eq!(stages(&next), [Recording]);
    }

    #[tokio::test]
    async fn only_the_latest_recordings_that_are_over_are_kept() {
        let mac = Mac::start("");
        for name in 0..=KEPT_PER_DEVICE as u8 {
            mac.record(&[name]).await;
        }

        let oldest = mac
            .push_to(&[0], 1, &[], Stop)
            .await
            .expect_err("forgotten");
        let next = mac.push_to(&[1], 1, &[], Stop).await.expect("kept");

        assert_eq!(code(&oldest), RpcErrorCode::Cancelled);
        assert_eq!(text(&next), "1");
    }

    #[tokio::test]
    async fn a_return_offer_that_lapsed_is_not_answered_again() {
        let mac = Mac::offering(testing::return_offer(None, |_, _| Ok(())));
        mac.push(0, &[1, 0], Audio).await.expect("recording");
        let stopped = mac.push(1, &[], Stop).await.expect("completed");
        tokio::time::pause();
        tokio::time::sleep(relay::SUBMIT_WAIT).await;
        mac.wait_until(NAME, |progress| progress.is_over).await;

        let again = mac.push(1, &[], Stop).await.expect("answered again");

        let offer =
            |events: &[wire::RelayEvent]| events.last().expect("COMPLETED").return_offer.clone();
        assert!(offer(&stopped).is_some());
        assert_eq!(offer(&again), None);
    }

    #[tokio::test]
    async fn declining_an_offer_keeps_the_delivered_text_for_cancel_and_stop_retries() {
        let mac = Mac::offering(testing::return_offer(None, |_, _| panic!("declined")));
        mac.push(0, &[1, 0], Audio).await.expect("recording");
        let mut completed = mac.push(1, &[], Stop).await.expect("completed");
        assert!(completed.last_mut().unwrap().return_offer.take().is_some());

        let cancelled = mac.push(2, &[], Cancel).await.expect("already typed");
        let again = mac.push(1, &[], Stop).await.expect("answered again");

        assert_eq!(cancelled, completed);
        assert_eq!(again, completed);
        let submit = mac.push(2, &[], Submit).await.expect_err("declined");
        assert_eq!(code(&submit), RpcErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn a_cancel_reaches_a_pending_submit_but_cannot_undo_a_pressed_return() {
        for pressed in [false, true] {
            let (checking, ready) = tokio::sync::oneshot::channel();
            let (resume, waiting) = std::sync::mpsc::channel();
            let mac = Arc::new(Mac::offering(testing::return_offer(
                None,
                move |_, cancel| {
                    checking.send(()).unwrap();
                    waiting.recv_timeout(WAIT).unwrap();
                    if !pressed && cancel.is_cancelled() {
                        return Err(DeliveryError::Cancelled);
                    }
                    Ok(())
                },
            )));
            mac.push(0, &[1, 0], Audio).await.expect("recording");
            let mut completed = mac.push(1, &[], Stop).await.expect("completed");
            let submitting = tokio::spawn({
                let mac = Arc::clone(&mac);
                async move { mac.push(2, &[], Submit).await }
            });
            tokio::time::timeout(WAIT, ready).await.unwrap().unwrap();
            let cancel = mac.push(3, &[], Cancel);
            tokio::pin!(cancel);
            assert!(cancel.as_mut().now_or_never().is_none());
            resume.send(()).unwrap();
            let cancelled = cancel.await.expect("already typed");
            let submitted = submitting.await.unwrap();
            if pressed {
                assert_eq!(stages(&cancelled).last(), Some(&OfferTaken));
                assert_eq!(submitted.unwrap(), cancelled);
            } else {
                completed.last_mut().unwrap().return_offer = None;
                assert_eq!(cancelled, completed);
                assert_eq!(code(&submitted.unwrap_err()), RpcErrorCode::Cancelled);
            }
        }
    }

    #[tokio::test]
    async fn a_cancel_at_any_index_cancels_the_recording() {
        for index in [0, 7] {
            let mac = Mac::start("");
            mac.push(0, &[1, 0], Audio).await.expect("recording");
            mac.push(1, &[2, 0], Audio).await.expect("taken");

            let cancelled = mac.push(index, &[], Cancel).await.expect_err("cancelled");
            let later = mac.push(2, &[], Stop).await.expect_err("over");

            assert_eq!(code(&cancelled), RpcErrorCode::Cancelled, "at {index}");
            assert_eq!(code(&later), RpcErrorCode::Cancelled, "at {index}");
        }
    }

    #[tokio::test]
    async fn a_cancel_reaches_a_recording_whose_stop_waits_for_its_text() {
        let (transcribed, transcribing) = std::sync::mpsc::channel();
        let mac = Arc::new(Mac::with(
            "",
            Counting {
                transcribing: Some(Mutex::new(transcribing)),
                ..Counting::default()
            },
        ));
        mac.push(0, &[1, 0], Audio).await.expect("recording");
        let stopping = tokio::spawn({
            let mac = Arc::clone(&mac);
            async move { mac.push(1, &[], Stop).await }
        });
        mac.wait_until(NAME, |progress| progress.has(Transcribing))
            .await;

        let cancelling = tokio::spawn({
            let mac = Arc::clone(&mac);
            async move { mac.push(2, &[], Cancel).await }
        });
        let recording = mac.held(NAME);
        tokio::time::timeout(WAIT, async {
            while recording.feeding.lock().await.fed < 3 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the cancel is fed");
        transcribed.send(()).unwrap();
        let stopped = stopping.await.unwrap().expect_err("cancelled");
        let cancelled = cancelling.await.unwrap().expect_err("cancelled");

        assert_eq!(code(&stopped), RpcErrorCode::Cancelled);
        assert_eq!(code(&cancelled), RpcErrorCode::Cancelled);
    }

    #[tokio::test]
    async fn a_repeat_asking_another_action_is_refused_and_the_recording_goes_on() {
        let mac = Mac::start("");
        mac.push(0, &[1, 0], Audio).await.expect("recording");
        mac.push(1, &[2, 0], Audio).await.expect("taken");

        let changed = mac.push(1, &[2, 0], Stop).await.expect_err("refused");
        let stopped = mac.push(2, &[], Stop).await.expect("completed");

        assert_eq!(code(&changed), RpcErrorCode::InvalidRequest);
        assert_eq!(text(&stopped), "2");
    }
}
