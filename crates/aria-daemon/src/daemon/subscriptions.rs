//! Bounded event streams for daemon subscribers.
//!
//! A full queue drops level events; other events close the subscription.
//! Disconnected subscribers are removed. A subscriber that attaches while a
//! system transcription runs gets the session's lines so far first.

use std::sync::Mutex;

use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::Status;

use crate::ipc::wire;
use aria_settings::rpc::RpcErrorCode;
use aria_voice::system_transcription::{CatchUp, SystemTranscriptionStage};

/// Each `aria ask` waiting on its reply holds one, beside the app and
/// `aria events`.
const MAX_SUBSCRIBERS: usize = 64;
/// Room for a full dictation's stages while the peer catches up.
pub(in crate::daemon) const EVENT_BUFFER: usize = 16;

pub(super) type EventStream = ReceiverStream<Result<wire::Event, Status>>;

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
    senders: Vec<mpsc::Sender<Result<wire::Event, Status>>>,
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
            let _ = sender.try_send(Ok(lines.into()));
        }
        registry.senders.push(sender);
        Ok(ReceiverStream::new(receiver))
    }

    pub(super) fn broadcast(&self, stage: impl Into<wire::Event>) {
        self.lock_registry()
            .send(stage.into(), Backlog::EndsTheSubscription);
    }

    /// Also keeps the lines a subscriber that attaches later starts from.
    pub(super) fn broadcast_system_transcription(&self, stage: SystemTranscriptionStage) {
        let event = stage.clone().into();
        let mut registry = self.lock_registry();
        registry.transcript.apply(&stage);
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
        self.senders
            .retain(|sender| match sender.try_send(Ok(event.clone())) {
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
    use tokio_stream::StreamExt;

    use aria_voice::dictation::{DictationStage, RecordingId};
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

    #[tokio::test]
    async fn a_vanished_subscriber_no_longer_holds_a_slot() {
        let subscriptions = Subscriptions::new();
        let streams = admitted(&subscriptions, MAX_SUBSCRIBERS);
        drop(streams);

        // No broadcast in between: admission alone must reap the dead.
        subscriptions
            .subscribe()
            .expect("a slot should be free once its holder vanished");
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
            subscriptions.broadcast(DictationStage::Recording {
                id: RecordingId(1),
                origin: aria_voice::dictation::RecordingOrigin::Local,
                delivery: aria_settings::DeliveryMode::Complete,
                route: aria_voice::dictation::TranscriptRoute::Deliver,
            });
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
        use aria_voice::system_transcription::TranscriptLine;
        use std::sync::Arc;

        let subscriptions = Subscriptions::new();
        let lines = SystemTranscriptionStage::LinesRevised {
            from: 0,
            lines: Vec::from([TranscriptLine {
                at_seconds: 0,
                label: Some(Arc::from("Speaker 1")),
                text: Arc::from("Hello."),
            }]),
        };
        subscriptions.broadcast_system_transcription(lines.clone());

        let mut stream = subscriptions.subscribe().expect("admitted");
        let stopped = SystemTranscriptionStage::Stopped {
            reason: StopReason::Asked,
            transcript: None,
        };
        subscriptions.broadcast_system_transcription(stopped.clone());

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
