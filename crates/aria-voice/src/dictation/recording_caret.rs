use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_platform::delivery::{CaretUpdate, Rect};

use super::cursor::PACER_POLL;
use super::{ActiveDictation, DictationEvent, DictationEventEmitter, ExecutionControl};

const STOP_POLL: Duration = Duration::from_millis(50);
const REFRESH: Duration = Duration::from_millis(250);
const NATIVE_REFRESH: Duration = Duration::from_millis(500);

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
pub(super) struct Feedback(OnceLock<Option<Worker>>);

struct Worker {
    pending: Weak<Mutex<Option<Job>>>,
    wake: mpsc::SyncSender<()>,
    thread: thread::JoinHandle<()>,
}

impl Worker {
    fn spawn() -> Option<Self> {
        let jobs = Arc::new(Mutex::new(None::<Job>));
        let pending = Arc::downgrade(&jobs);
        let (wake, receive) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("aria-recording-caret".into())
            .spawn(move || {
                for () in receive {
                    let job = jobs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .take()
                        .expect("each wake has a pending recording caret");
                    if std::panic::catch_unwind(AssertUnwindSafe(job)).is_err() {
                        tracing::error!("recording caret failed");
                    }
                }
            })
            .inspect_err(|error| tracing::warn!(%error, "recording caret unavailable"))
            .ok()?;
        Some(Self {
            pending,
            wake,
            thread,
        })
    }

    fn submit(&self, job: Job) {
        let Some(pending) = self.pending.upgrade() else {
            tracing::warn!("recording caret worker stopped");
            return;
        };
        // A replacement inherits the queued wake, even if the worker has
        // received it but hasn't taken the job yet.
        let replaced = pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(job);
        if replaced.is_none() && self.wake.try_send(()).is_err() {
            tracing::warn!("recording caret worker stopped");
        }
    }
}

impl Drop for Feedback {
    fn drop(&mut self) {
        if let Some(Some(worker)) = self.0.take() {
            drop(worker.wake);
            if worker.thread.join().is_err() {
                tracing::error!("recording caret worker panicked");
            }
        }
    }
}

pub(super) struct Tracking(mpsc::SyncSender<Instant>);

impl Tracking {
    pub(super) fn posted(&self) {
        // One pending read covers every post the app has applied by then.
        let _ = self.0.try_send(Instant::now());
    }
}

impl Feedback {
    pub(super) fn start(
        &self,
        sample: Option<impl FnMut(&CancelToken) -> CaretUpdate + Send + 'static>,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Option<Tracking> {
        let mut sample = sample?;
        let worker = self.0.get_or_init(Worker::spawn).as_ref()?;
        let active = ActiveDictation::new(Arc::clone(control));
        let recording = control.recording_id();
        let events = events.clone();
        let (posts, posted) = mpsc::sync_channel(1);
        worker.submit(Box::new(move || {
            let cancel = CancelToken::from_fn(move || !active.is_recording() || active.is_ending());
            let mut overlay = Overlay::default();
            while !cancel.is_cancelled() {
                let before = posted.try_recv();
                if before == Err(mpsc::TryRecvError::Disconnected) {
                    break;
                }
                let start = Instant::now();
                let update = sample(&cancel);
                let pending = posted.try_recv();
                if cancel.is_cancelled() || pending == Err(mpsc::TryRecvError::Disconnected) {
                    break;
                }
                let now = Instant::now();
                let mut until = match update {
                    CaretUpdate::Unavailable => break,
                    CaretUpdate::Native => now + NATIVE_REFRESH,
                    CaretUpdate::Overlay(caret) => {
                        if overlay.observe(caret, now, now - start) {
                            events.emit(DictationEvent::RecordingCaret { recording, caret });
                        }
                        now + overlay.delay
                    }
                };
                if let Ok(post) = pending.or(before) {
                    until = overlay.after_post(start, post, until);
                }
                // A stop can precede the last transcription result by seconds.
                while let Some(left) = until.checked_duration_since(Instant::now()) {
                    match posted.recv_timeout(left.min(STOP_POLL)) {
                        Ok(post) => until = overlay.after_post(start, post, until),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                    if cancel.is_cancelled() {
                        return;
                    }
                }
            }
        }));
        Some(Tracking(posts))
    }
}

#[derive(Default)]
struct Overlay {
    last_sent: Option<(Rect, Instant)>,
    delay: Duration,
    polling: Polling,
}

#[derive(Default, PartialEq)]
enum Polling {
    #[default]
    BackingOff,
    Responsive,
    PostPending,
}

impl Overlay {
    fn after_post(&mut self, start: Instant, post: Instant, until: Instant) -> Instant {
        if self.polling == Polling::BackingOff {
            return until;
        }
        self.polling = Polling::PostPending;
        // Posting a key precedes the app applying it. Leave room for that
        // update, without postponing a read already due or queuing another.
        until.min((post + PACER_POLL / 4).max(start + PACER_POLL / 2))
    }

    fn observe(&mut self, position: Option<Rect>, now: Instant, cost: Duration) -> bool {
        let changed = self.last_sent.map(|(rect, _)| rect) != position;
        let pending = self.polling == Polling::PostPending;
        if position.is_none() || cost >= PACER_POLL / 2 {
            self.polling = Polling::BackingOff;
            self.delay = (self.delay.max(PACER_POLL * 2) * 2).min(REFRESH);
        } else {
            self.polling = Polling::Responsive;
            // The first read after a post can still see the old selection.
            self.delay = if changed || pending {
                PACER_POLL - cost
            } else {
                (self.delay.max(PACER_POLL) * 2).min(REFRESH / 2)
            };
        }
        // The client expires stale positions even if it misses the hide.
        if changed
            || self
                .last_sent
                .is_some_and(|(_, sent)| now - sent >= REFRESH)
        {
            self.last_sent = position.map(|rect| (rect, now));
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::{DeliveryMode, StopMode, TranscriptRoute};

    #[test]
    fn the_caret_appears_before_speech_and_a_stop_discards_an_in_flight_read() {
        let feedback = Feedback::default();
        let timeout = Duration::from_secs(2);
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let control = ExecutionControl::for_test(StopMode::Manual);
            let (send, frames) = mpsc::channel();
            let events = DictationEventEmitter::forwarded_by(move |event| {
                if let DictationEvent::RecordingCaret { recording, caret } = event {
                    send.send((recording, caret)).unwrap();
                }
            });
            let guard = control
                .start_recording(mode, TranscriptRoute::Deliver, &events)
                .unwrap();
            let first = Rect {
                x: 10.0,
                y: 20.0,
                width: 0.0,
                height: 18.0,
            };
            let (send, reads) = mpsc::channel();
            let (started, pending) = mpsc::channel();
            let read = move |_: &CancelToken| {
                started.send(()).unwrap();
                CaretUpdate::Overlay(reads.recv_timeout(timeout).unwrap())
            };
            {
                let _tracking = feedback.start(Some(read), &control, &events).unwrap();
                for caret in [Some(first), None, Some(Rect { x: 40.0, ..first })] {
                    pending.recv_timeout(timeout).unwrap();
                    send.send(caret).unwrap();
                    assert_eq!(
                        frames.recv_timeout(timeout).unwrap(),
                        (control.recording_id(), caret)
                    );
                }
                pending.recv_timeout(timeout).unwrap();
                control.request_recording_stop();
                send.send(Some(first)).unwrap();
            }
            drop(guard);
            drop(events);
            assert_eq!(
                frames.recv_timeout(timeout),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
        }
    }

    #[test]
    fn the_latest_press_replaces_an_ended_press_waiting_for_restoration() {
        let feedback = Feedback::default();
        struct Restore {
            release: mpsc::Receiver<()>,
            restored: mpsc::Sender<()>,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                if self.release.recv_timeout(Duration::from_secs(2)).is_ok() {
                    let _ = self.restored.send(());
                }
            }
        }

        let timeout = Duration::from_secs(2);
        let events = DictationEventEmitter::unsubscribed();
        let press = || {
            let control = ExecutionControl::for_test(StopMode::Manual);
            let guard = control
                .start_recording(DeliveryMode::Complete, TranscriptRoute::Deliver, &events)
                .unwrap();
            (control, guard)
        };
        let (release, waiting) = mpsc::channel();
        let (send, restored) = mpsc::channel();
        let restore = Restore {
            release: waiting,
            restored: send,
        };
        let (shown, visible) = mpsc::channel();
        let first = move |_: &CancelToken| {
            let _held = &restore;
            shown.send(()).unwrap();
            CaretUpdate::Native
        };
        let (control, guard) = press();
        {
            let _tracking = feedback.start(Some(first), &control, &events).unwrap();
            visible.recv_timeout(timeout).unwrap();
            control.request_recording_stop();
        }
        drop(guard);

        let (control, guard) = press();
        let second = |_: &CancelToken| CaretUpdate::Unavailable;
        {
            let _tracking = feedback.start(Some(second), &control, &events).unwrap();
            control.request_recording_stop();
        }
        drop(guard);

        let (send, order) = mpsc::channel();
        let latest = move |_: &CancelToken| {
            send.send(restored.try_recv()).unwrap();
            CaretUpdate::Native
        };
        let (control, _guard) = press();
        {
            let _tracking = feedback.start(Some(latest), &control, &events).unwrap();
            release.send(()).unwrap();
            assert_eq!(order.recv_timeout(timeout).unwrap(), Ok(()));
            control.cancel();
        }
    }

    #[test]
    fn a_stalled_read_does_not_hold_delivery_or_replay_finished_presses() {
        let timeout = Duration::from_secs(2);
        let feedback = Feedback::default();
        let (send, frames) = mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let DictationEvent::RecordingCaret { .. } = event {
                send.send(()).unwrap();
            }
        });
        let press = || {
            let control = ExecutionControl::for_test(StopMode::Manual);
            let guard = control
                .start_recording(DeliveryMode::Complete, TranscriptRoute::Deliver, &events)
                .unwrap();
            (control, guard)
        };
        let (entered, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let read = move |_: &CancelToken| {
            entered.send(()).unwrap();
            stalled.recv_timeout(timeout).unwrap();
            CaretUpdate::Overlay(Some(Rect {
                x: 1.0,
                y: 2.0,
                width: 0.0,
                height: 18.0,
            }))
        };
        let (control, guard) = press();
        let stopped = {
            let tracking = feedback.start(Some(read), &control, &events).unwrap();
            reading.recv_timeout(timeout).unwrap();
            for _ in 0..10 {
                tracking.posted();
            }
            control.request_recording_stop();
            Instant::now()
        };
        let elapsed = stopped.elapsed();
        drop(guard);
        let (sampled, samples) = mpsc::channel();
        for _ in 0..2 {
            let (control, _guard) = press();
            let sampled = sampled.clone();
            let sample = move |_: &CancelToken| {
                sampled.send(()).unwrap();
                CaretUpdate::Unavailable
            };
            let _tracking = feedback.start(Some(sample), &control, &events).unwrap();
            control.request_recording_stop();
        }
        release
            .send(())
            .expect("delivery returned before the read finished");
        drop(feedback);
        assert!(samples.try_recv().is_err());
        assert!(frames.try_recv().is_err());
        eprintln!("stalled caret: transcription return to delivery handoff {elapsed:?}");
    }

    #[test]
    fn idle_carets_refresh_before_expiry_and_missing_carets_hide_once() {
        let mut overlay = Overlay::default();
        let start = Instant::now();
        let caret = Some(Rect {
            x: 5.0,
            y: 8.0,
            width: 0.0,
            height: 12.0,
        });
        assert!(overlay.observe(caret, start, Duration::ZERO));
        assert!(!overlay.observe(caret, start + PACER_POLL, Duration::ZERO));
        assert!(overlay.delay > PACER_POLL);
        assert!(overlay.observe(caret, start + REFRESH, Duration::ZERO));
        let hide = start + REFRESH + PACER_POLL;
        assert!(overlay.observe(None, hide, Duration::ZERO));
        let until = hide + overlay.delay;
        assert_eq!(overlay.after_post(hide, hide, until), until);
        assert!(!overlay.observe(None, start + REFRESH * 3, Duration::ZERO));
        assert_eq!(overlay.delay, REFRESH);
        assert!(overlay.observe(caret, start + REFRESH * 4, Duration::ZERO));
        assert_eq!(overlay.delay, PACER_POLL);
    }

    #[test]
    fn typing_wakes_an_idle_overlay_and_a_late_selection_keeps_up() {
        let mut overlay = Overlay::default();
        let first = Rect {
            x: 10.0,
            y: 20.0,
            width: 0.0,
            height: 18.0,
        };
        let start = Instant::now();
        let cost = Duration::from_millis(4);
        assert!(overlay.observe(Some(first), start + cost, cost));
        let idle = start + PACER_POLL;
        assert!(!overlay.observe(Some(first), idle + cost, cost));
        let post = idle + PACER_POLL;
        let wake = overlay.after_post(idle, post, idle + cost + overlay.delay);
        assert!(wake > post && wake < post + PACER_POLL);
        assert_eq!(overlay.after_post(idle, post + cost, wake), wake);

        assert!(!overlay.observe(Some(first), wake + cost, cost));
        let next = wake + cost + overlay.delay;
        assert!(next <= wake + PACER_POLL);
        let moved = Rect { x: 20.0, ..first };
        assert!(overlay.observe(Some(moved), next + cost, cost));
        assert!(cost + overlay.delay <= PACER_POLL);
        assert!(!overlay.observe(Some(moved), next + PACER_POLL + cost, cost));
        assert!(overlay.delay > PACER_POLL);
    }

    #[test]
    fn a_slow_app_gets_a_break_even_while_its_caret_moves() {
        let mut overlay = Overlay::default();
        let mut now = Instant::now();
        for x in 0..4 {
            let caret = Rect {
                x: f64::from(x),
                y: 8.0,
                width: 0.0,
                height: 12.0,
            };
            assert!(overlay.observe(Some(caret), now, PACER_POLL));
            assert!(overlay.delay > PACER_POLL);
            let until = now + overlay.delay;
            assert_eq!(overlay.after_post(now, now, until), until);
            now += overlay.delay;
        }
        assert_eq!(overlay.delay, REFRESH);
    }
}
