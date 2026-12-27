//! Bounded event streams for daemon subscribers.
//!
//! A full queue drops incoming levels and ghosts. Other events that need
//! queue space close the subscription. Only the latest caret bypasses the queue.
//! Disconnected subscribers are removed. A subscriber that attaches while a
//! system transcription runs gets the session's lines so far first.

use std::pin::Pin;
use std::sync::Mutex;

use tokio::sync::{mpsc, watch};
use tokio_stream::Stream;
use tonic::Status;

use crate::ipc::wire;
use aria_platform::delivery::Rect;
use aria_settings::rpc::RpcErrorCode;
use aria_voice::dictation::{DictationEvent, RecordingId};
use aria_voice::system_transcription::{CatchUp, SessionStage};

/// Each `aria ask` waiting on its reply holds one, beside the app and
/// `aria events`.
const MAX_SUBSCRIBERS: usize = 64;
/// Room for a full dictation's stages while the peer catches up.
pub(in crate::daemon) const EVENT_BUFFER: usize = 16;

pub(super) type EventStream = Pin<Box<dyn Stream<Item = Result<wire::Event, Status>> + Send>>;

#[derive(Clone, Copy)]
struct CaretFrame {
    recording: RecordingId,
    caret: Option<Rect>,
}

struct Subscriber {
    events: mpsc::Receiver<wire::Event>,
    caret: watch::Receiver<Option<CaretFrame>>,
    announced: Option<RecordingId>,
}

impl Subscriber {
    async fn next(&mut self) -> Option<wire::Event> {
        loop {
            tokio::select! {
                biased;
                event = self.events.recv() => {
                    let event = event?;
                    if let Some(wire::event::Payload::Dictation(stage)) = &event.payload
                        && stage.stage() == wire::DictationStage::Recording
                    {
                        self.announced = Some(RecordingId(stage.recording_id));
                    }
                    return Some(event);
                }
                Ok(()) = self.caret.changed() => {
                    let frame = *self.caret.borrow_and_update();
                    // A stage can arrive between polling the queue and reading the frame.
                    if !self.events.is_empty() || self.events.is_closed() {
                        self.caret.mark_changed();
                    } else if let Some(CaretFrame { recording, caret }) = frame
                        && Some(recording) == self.announced
                    {
                        return Some(DictationEvent::RecordingCaret { recording, caret }.into());
                    }
                },
            }
        }
    }
}

/// What a subscriber that cannot take an event right now loses by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Backlog {
    EndsTheSubscription,
    CostsAnEvent,
}

pub(super) struct Subscriptions {
    registry: Mutex<Registry>,
}

struct Registry {
    senders: Vec<mpsc::Sender<wire::Event>>,
    recording: Option<RecordingId>,
    caret: watch::Sender<Option<CaretFrame>>,
    /// Under the senders' lock, so a subscriber gets the lines so far, then
    /// every later stage, none twice.
    transcript: CatchUp,
    /// Set by `close_all`; a closed registry admits nobody, so a `Subscribe`
    /// racing a shutdown cannot register a stream the drain would wait on.
    closed: bool,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum SubscribeError {
    #[error("subscriber capacity is exhausted")]
    Exhausted,

    #[error("the daemon is stopping")]
    ShuttingDown,
}

impl From<&SubscribeError> for RpcErrorCode {
    fn from(refusal: &SubscribeError) -> Self {
        match refusal {
            SubscribeError::Exhausted => Self::Busy,
            SubscribeError::ShuttingDown => Self::ShuttingDown,
        }
    }
}

impl Subscriptions {
    pub(super) fn new() -> Self {
        Self {
            registry: Mutex::new(Registry {
                senders: Vec::new(),
                recording: None,
                caret: watch::channel(None).0,
                transcript: CatchUp::default(),
                closed: false,
            }),
        }
    }

    /// Registers before returning, so no event can slip past a stream the
    /// caller is about to hand out.
    pub(super) fn subscribe(&self) -> Result<EventStream, SubscribeError> {
        let mut registry = self.lock_registry();
        if registry.closed {
            return Err(SubscribeError::ShuttingDown);
        }
        registry.senders.retain(|sender| !sender.is_closed());
        if registry.senders.len() >= MAX_SUBSCRIBERS {
            return Err(SubscribeError::Exhausted);
        }
        let (sender, receiver) = mpsc::channel(EVENT_BUFFER);
        if let Some(lines) = registry.transcript.revision() {
            // The queue is empty, so the lines always fit.
            let _ = sender.try_send(lines.into());
        }
        registry.senders.push(sender);
        let subscriber = Subscriber {
            events: receiver,
            caret: registry.caret.subscribe(),
            announced: None,
        };
        Ok(Box::pin(futures_util::stream::unfold(
            subscriber,
            |mut subscriber| async move {
                let event = subscriber.next().await?;
                Some((Ok(event), subscriber))
            },
        )))
    }

    pub(super) fn broadcast_caret(&self, recording: RecordingId, caret: Option<Rect>) {
        let registry = self.lock_registry();
        if registry.recording == Some(recording) {
            let _ = registry.caret.send(Some(CaretFrame { recording, caret }));
        }
    }

    pub(super) fn broadcast(&self, stage: impl Into<wire::Event>) {
        self.lock_registry()
            .send(stage.into(), Backlog::EndsTheSubscription);
    }

    /// Also keeps the lines a subscriber that attaches later starts from.
    pub(super) fn broadcast_session(&self, stage: &SessionStage) {
        let event = stage.clone().into();
        let mut registry = self.lock_registry();
        registry.transcript.apply(stage);
        registry.send(event, Backlog::EndsTheSubscription);
    }

    /// Drops the event when the queue is full, keeping the subscription open.
    pub(super) fn broadcast_lossy(&self, stage: impl Into<wire::Event>) {
        self.lock_registry()
            .send(stage.into(), Backlog::CostsAnEvent);
    }

    /// Ends every stream and refuses new ones, so a shutdown drain never
    /// waits on a subscriber.
    pub(super) fn close_all(&self) {
        let mut registry = self.lock_registry();
        registry.closed = true;
        registry.senders.clear();
    }

    fn lock_registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Registry {
    fn send(&mut self, event: wire::Event, backlog: Backlog) {
        if let Some(wire::event::Payload::Dictation(stage)) = &event.payload {
            use wire::DictationStage;
            match stage.stage() {
                DictationStage::Recording => self.recording = Some(RecordingId(stage.recording_id)),
                DictationStage::Transcribing
                | DictationStage::Delivering
                | DictationStage::Delivered
                | DictationStage::Cancelled
                | DictationStage::Failed => {
                    self.recording = None;
                    self.caret.send_replace(None);
                }
                // Clearing on receipt would discard refreshes sent after this stage.
                DictationStage::SegmentQueued => {
                    self.caret.send_replace(None);
                }
                _ => {}
            }
        }
        self.senders
            .retain(|sender| match sender.try_send(event.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    if backlog == Backlog::CostsAnEvent {
                        return true;
                    }
                    tracing::debug!("dropping a subscriber that stopped taking events");
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            });
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt;
    use tokio_stream::StreamExt;

    use aria_voice::dictation::DictationStage;
    use aria_voice::system_transcription::StopReason;

    use super::*;

    fn admitted(subscriptions: &Subscriptions, count: usize) -> Vec<EventStream> {
        (0..count)
            .map(|_subscriber| {
                subscriptions
                    .subscribe()
                    .expect("the subscription should be admitted")
            })
            .collect()
    }

    fn recording(id: RecordingId) -> DictationStage {
        DictationStage::Recording {
            id,
            origin: aria_voice::dictation::RecordingOrigin::Local,
            delivery: aria_settings::DeliveryMode::Complete,
            route: aria_voice::dictation::TranscriptRoute::Deliver,
        }
    }

    const POSITION: Rect = Rect {
        x: 10.0,
        y: 20.0,
        width: 0.0,
        height: 18.0,
    };

    fn next(stream: &mut EventStream) -> wire::Event {
        stream
            .next()
            .now_or_never()
            .expect("an event is ready")
            .expect("the subscription is open")
            .expect("not a status")
    }

    fn subscribed() -> (Subscriptions, EventStream) {
        let subscriptions = Subscriptions::new();
        let stream = subscriptions.subscribe().unwrap();
        (subscriptions, stream)
    }

    #[tokio::test]
    async fn progress_overtakes_the_latest_caret_without_losing_queue_space() {
        let (subscriptions, mut stream) = subscribed();
        let id = RecordingId(1);
        subscriptions.broadcast(recording(id));
        for x in 0..EVENT_BUFFER * 2 {
            subscriptions.broadcast_caret(
                id,
                Some(Rect {
                    x: x as f64,
                    ..POSITION
                }),
            );
        }
        subscriptions.broadcast_caret(id, None);
        for _ in 1..EVENT_BUFFER {
            subscriptions.broadcast(DictationStage::SegmentDelivered);
        }
        assert_eq!(next(&mut stream), wire::Event::from(recording(id)));
        for _ in 1..EVENT_BUFFER {
            assert_eq!(
                next(&mut stream),
                wire::Event::from(DictationStage::SegmentDelivered)
            );
        }
        assert_eq!(
            next(&mut stream),
            wire::Event::from(DictationEvent::RecordingCaret {
                recording: id,
                caret: None,
            })
        );
        subscriptions.broadcast(DictationStage::Transcribing);
        subscriptions.close_all();
        assert_eq!(
            next(&mut stream),
            wire::Event::from(DictationStage::Transcribing)
        );
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn stale_carets_do_not_outlive_a_recording_or_a_subscription() {
        let (subscriptions, mut stream) = subscribed();
        let first = RecordingId(1);
        let second = RecordingId(2);
        subscriptions.broadcast(recording(first));
        subscriptions.broadcast_caret(first, Some(POSITION));
        let mut late = subscriptions.subscribe().unwrap();
        assert!(late.next().now_or_never().is_none());
        subscriptions.broadcast(DictationStage::Cancelled);
        for stage in [recording(first), DictationStage::Cancelled] {
            assert_eq!(next(&mut stream), wire::Event::from(stage));
        }
        assert!(stream.next().now_or_never().is_none());
        subscriptions.broadcast(recording(second));
        subscriptions.broadcast_caret(first, Some(POSITION));
        assert_eq!(next(&mut stream), wire::Event::from(recording(second)));
        assert!(stream.next().now_or_never().is_none());
        subscriptions.broadcast_caret(second, Some(POSITION));
        subscriptions.broadcast_caret(first, None);
        assert_eq!(
            next(&mut stream),
            wire::Event::from(DictationEvent::RecordingCaret {
                recording: second,
                caret: Some(POSITION),
            })
        );
        subscriptions.broadcast_caret(second, None);
        subscriptions.close_all();
        assert!(stream.next().await.is_none());
    }

    #[test]
    fn a_queued_segment_hides_the_old_position_but_accepts_refreshes() {
        let (subscriptions, mut stream) = subscribed();
        let id = RecordingId(1);
        subscriptions.broadcast(recording(id));
        subscriptions.broadcast_caret(id, Some(POSITION));
        subscriptions.broadcast(DictationStage::SegmentQueued);
        for stage in [recording(id), DictationStage::SegmentQueued] {
            assert_eq!(next(&mut stream), wire::Event::from(stage));
        }
        assert!(stream.next().now_or_never().is_none());
        for _ in 0..2 {
            subscriptions.broadcast_caret(id, Some(POSITION));
            assert_eq!(
                next(&mut stream),
                wire::Event::from(DictationEvent::RecordingCaret {
                    recording: id,
                    caret: Some(POSITION),
                })
            );
        }
    }

    #[test]
    fn a_refresh_after_queueing_survives_until_each_subscriber_polls() {
        let (subscriptions, mut fast) = subscribed();
        let mut slow = subscriptions.subscribe().unwrap();
        let id = RecordingId(1);
        subscriptions.broadcast(recording(id));
        subscriptions.broadcast_caret(id, Some(POSITION));
        subscriptions.broadcast(DictationStage::SegmentQueued);
        for stage in [recording(id), DictationStage::SegmentQueued] {
            assert_eq!(next(&mut fast), wire::Event::from(stage));
        }
        assert!(fast.next().now_or_never().is_none());

        let moved = Rect {
            x: 42.0,
            ..POSITION
        };
        subscriptions.broadcast_caret(id, Some(moved));
        let refresh = wire::Event::from(DictationEvent::RecordingCaret {
            recording: id,
            caret: Some(moved),
        });
        assert_eq!(next(&mut fast), refresh);
        for stage in [recording(id), DictationStage::SegmentQueued] {
            assert_eq!(next(&mut slow), wire::Event::from(stage));
        }
        assert_eq!(next(&mut slow), refresh);
        assert!(slow.next().now_or_never().is_none());
    }

    #[test]
    fn a_vanished_subscriber_no_longer_holds_a_slot() {
        let subscriptions = Subscriptions::new();
        let streams = admitted(&subscriptions, MAX_SUBSCRIBERS);
        drop(streams);

        // No broadcast in between: admission alone must reap the dead.
        let mut replacement = subscriptions
            .subscribe()
            .expect("a slot should be free once its holder vanished");
        let stage = recording(RecordingId(1));
        subscriptions.broadcast(stage.clone());
        assert_eq!(next(&mut replacement), wire::Event::from(stage));
    }

    #[tokio::test]
    async fn a_subscriber_past_the_limit_is_refused() {
        let subscriptions = Subscriptions::new();
        let _streams = admitted(&subscriptions, MAX_SUBSCRIBERS);

        assert!(matches!(
            subscriptions.subscribe(),
            Err(SubscribeError::Exhausted)
        ));
    }

    #[tokio::test]
    async fn a_subscriber_that_stops_taking_events_is_evicted() {
        let subscriptions = Subscriptions::new();
        let _wedged = subscriptions
            .subscribe()
            .expect("the subscription should be admitted");

        for _event in 0..=EVENT_BUFFER {
            subscriptions.broadcast(recording(RecordingId(1)));
        }

        // Its slot is free again even though the stream was never dropped.
        let _streams = admitted(&subscriptions, MAX_SUBSCRIBERS);
    }

    #[tokio::test]
    async fn a_broadcast_reaches_every_subscriber() {
        let subscriptions = Subscriptions::new();
        let mut streams = admitted(&subscriptions, 2);

        subscriptions.broadcast(DictationStage::Delivered {
            outcome: None,
            words: 0,
        });

        for stream in &mut streams {
            let event = stream
                .next()
                .await
                .expect("the event should arrive")
                .expect("the event should not be a status");
            assert_eq!(
                event,
                wire::Event::from(DictationStage::Delivered {
                    outcome: None,
                    words: 0
                })
            );
        }
    }

    #[tokio::test]
    async fn a_subscriber_that_attaches_mid_session_gets_the_lines_so_far_first() {
        use aria_voice::system_transcription::{
            SpeakerModel, SystemTranscriptionStage, TranscriptLine,
        };
        use std::sync::Arc;

        let subscriptions = Subscriptions::new();
        let of_session = |stage| SessionStage {
            session_id: Arc::from("s"),
            stage,
        };
        subscriptions.broadcast_session(&of_session(SystemTranscriptionStage::Started {
            transcript: Arc::from(std::path::Path::new("/tmp/transcript.txt")),
            speaker_model: SpeakerModel::Installed,
        }));
        let lines = of_session(SystemTranscriptionStage::LinesRevised {
            from: 0,
            lines: Vec::from([TranscriptLine {
                at_seconds: 0,
                label: Some(Arc::from("Speaker 1")),
                text: Arc::from("Hello."),
            }]),
        });
        subscriptions.broadcast_session(&lines);

        let mut stream = subscriptions.subscribe().expect("admitted");
        let stopped = of_session(SystemTranscriptionStage::Stopped {
            reason: StopReason::Asked,
            transcript: None,
            entry: None,
            note_pending: false,
            transcript_empty: true,
        });
        subscriptions.broadcast_session(&stopped);

        let mut next = async || {
            stream
                .next()
                .await
                .expect("an event arrives")
                .expect("not a status")
        };
        assert_eq!(next().await, wire::Event::from(lines));
        assert_eq!(
            next().await,
            wire::Event::from(stopped),
            "then every stage after them"
        );
        let mut late = subscriptions.subscribe().expect("admitted");
        subscriptions.close_all();
        assert!(
            late.next().await.is_none(),
            "a session that ended leaves nothing to send"
        );
    }

    #[tokio::test]
    async fn close_all_ends_every_stream_and_admits_nobody() {
        let subscriptions = Subscriptions::new();
        let mut streams = admitted(&subscriptions, 2);

        subscriptions.broadcast(DictationStage::Delivered {
            outcome: None,
            words: 0,
        });
        subscriptions.close_all();

        for stream in &mut streams {
            let event = stream
                .next()
                .await
                .expect("the event should arrive before the stream ends")
                .expect("the event should not be a status");
            assert_eq!(
                event,
                wire::Event::from(DictationStage::Delivered {
                    outcome: None,
                    words: 0
                })
            );
            assert!(
                stream.next().await.is_none(),
                "close_all should end the stream"
            );
        }
        assert!(matches!(
            subscriptions.subscribe(),
            Err(SubscribeError::ShuttingDown)
        ));
    }
}
