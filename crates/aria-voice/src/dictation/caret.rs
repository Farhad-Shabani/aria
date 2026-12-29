use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use aria_kit::cancel::CancelToken;
use aria_platform::delivery::{CaretSample, CaretUpdate, CaretWatch, Rect, TargetFocus};

use super::cursor::PACER_POLL;
use super::{ActiveDictation, DictationEvent, DictationEventEmitter, ExecutionControl};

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
        // The worker may have received the wake without taking the job yet.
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

pub(super) struct Tracking {
    posts: Option<mpsc::SyncSender<Instant>>,
    control: Arc<ExecutionControl>,
}

impl Tracking {
    pub(super) fn posted(&self) {
        // One pending read covers every post the app has applied by then.
        if let Some(posts) = &self.posts {
            let _ = posts.try_send(Instant::now());
            self.control.notify_watch();
        }
    }
}

impl Drop for Tracking {
    fn drop(&mut self) {
        self.posts.take();
        self.control.notify_watch();
    }
}

impl Feedback {
    pub(super) fn start(
        &self,
        sample: Option<
            impl FnMut(&CancelToken, CaretWatch) -> Option<CaretSample> + Send + 'static,
        >,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
    ) -> Option<Tracking> {
        let mut sample = sample?;
        let worker = self.0.get_or_init(Worker::spawn).as_ref()?;
        let tracking_control = Arc::clone(control);
        let control = Arc::clone(control);
        let active = ActiveDictation::new(Arc::clone(&control));
        let recording = control.recording_id();
        let events = events.clone();
        let (posts, posted) = mpsc::sync_channel(1);
        worker.submit(Box::new(move || {
            let sampling = Arc::clone(&control);
            let cancel = CancelToken::from_fn(move || !sampling.is_open());
            let mut overlay = Overlay::default();
            while let Some(watch) = watch_mode(&active, &control) {
                let before = posted.try_recv();
                if before == Err(mpsc::TryRecvError::Disconnected) {
                    break;
                }
                if watch == CaretWatch::FocusOnly
                    && overlay.observe(None, Instant::now(), Duration::ZERO)
                {
                    events.emit(DictationEvent::RecordingCaret {
                        recording,
                        caret: None,
                    });
                }
                let epoch = control.focus_epoch();
                let start = Instant::now();
                let update = sample(&cancel, watch);
                let pending = posted.try_recv();
                if cancel.is_cancelled() || pending == Err(mpsc::TryRecvError::Disconnected) {
                    break;
                }
                let Some(CaretSample { caret, focus }) = update else {
                    break;
                };
                let now = Instant::now();
                if watch.checks_focus() {
                    control.update_focus(epoch, focus);
                }
                if watch.shows_cursor() && !active.is_recording() {
                    continue;
                }
                // Stop and unavailable recording cursors suspend sampling, not
                // the press: a later post can still arm Return.
                let mut until = match (watch, caret) {
                    (CaretWatch::Paused, _)
                    | (CaretWatch::RecordingOnly, CaretUpdate::Unavailable) => None,
                    (_, CaretUpdate::Unavailable | CaretUpdate::Native) => {
                        let delay =
                            if focus == TargetFocus::Blocked || watch == CaretWatch::FocusOnly {
                                REFRESH
                            } else {
                                NATIVE_REFRESH
                            };
                        Some(now + delay)
                    }
                    (_, CaretUpdate::Overlay(caret)) => {
                        if watch.shows_cursor() && overlay.observe(caret, now, now - start) {
                            events.emit(DictationEvent::RecordingCaret { recording, caret });
                        }
                        Some(now + overlay.delay)
                    }
                };
                if let Ok(post) = pending.or(before) {
                    until = until.map(|end| overlay.after_post(start, post, end));
                }
                let mut seen = control.watch_version();
                while watch_mode(&active, &control) == Some(watch) {
                    match posted.try_recv() {
                        Ok(post) => {
                            until = until.map(|end| overlay.after_post(start, post, end));
                            continue;
                        }
                        Err(mpsc::TryRecvError::Disconnected) => return,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                    let wait = match until {
                        Some(end) => {
                            let left = end.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                break;
                            }
                            Some(left)
                        }
                        None => control.remaining(),
                    };
                    seen = control.wait_watch(seen, wait);
                }
            }
        }));
        Some(Tracking {
            posts: Some(posts),
            control: tracking_control,
        })
    }
}

fn watch_mode(active: &ActiveDictation, control: &ExecutionControl) -> Option<CaretWatch> {
    if !control.is_open() {
        return None;
    }
    match (active.is_recording(), control.is_return_armed()) {
        (true, true) => Some(CaretWatch::RecordingAndFocus),
        (true, false) => Some(CaretWatch::RecordingOnly),
        (false, true) => Some(CaretWatch::FocusOnly),
        (false, false) => Some(CaretWatch::Paused),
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
        // Give the app time to apply the key without delaying an earlier read.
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
    use crate::dictation::execution::RecordingGuard;
    use crate::dictation::{DeliveryMode, TranscriptRoute};

    const TIMEOUT: Duration = Duration::from_secs(2);
    const CARET: Rect = Rect {
        x: 10.0,
        y: 20.0,
        width: 0.0,
        height: 18.0,
    };

    fn press(events: &DictationEventEmitter) -> (Arc<ExecutionControl>, RecordingGuard) {
        let control = ExecutionControl::for_test();
        let guard = control
            .start_recording(DeliveryMode::Complete, TranscriptRoute::Deliver, events)
            .unwrap();
        (control, guard)
    }

    #[test]
    fn the_caret_appears_before_speech_and_a_stop_discards_an_in_flight_read() {
        let feedback = Feedback::default();
        let (send, frames) = mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let DictationEvent::RecordingCaret { recording, caret } = event {
                send.send((recording, caret)).unwrap();
            }
        });
        let (control, guard) = press(&events);
        let (send, reads) = mpsc::channel();
        let (started, pending) = mpsc::channel();
        let read = move |_: &CancelToken, watch: CaretWatch| {
            if !watch.shows_cursor() {
                return None;
            }
            started.send(()).unwrap();
            Some(CaretSample {
                caret: CaretUpdate::Overlay(reads.recv_timeout(TIMEOUT).unwrap()),
                focus: TargetFocus::Ready,
            })
        };
        {
            let _tracking = feedback.start(Some(read), &control, &events).unwrap();
            for caret in [Some(CARET), None, Some(Rect { x: 40.0, ..CARET })] {
                pending.recv_timeout(TIMEOUT).unwrap();
                send.send(caret).unwrap();
                assert_eq!(
                    frames.recv_timeout(TIMEOUT).unwrap(),
                    (control.recording_id(), caret)
                );
            }
            pending.recv_timeout(TIMEOUT).unwrap();
            control.request_recording_stop();
            send.send(Some(CARET)).unwrap();
        }
        drop(guard);
        drop(events);
        assert_eq!(
            frames.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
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
                if self.release.recv_timeout(TIMEOUT).is_ok() {
                    let _ = self.restored.send(());
                }
            }
        }

        let events = DictationEventEmitter::unsubscribed();
        let (release, waiting) = mpsc::channel();
        let (send, restored) = mpsc::channel();
        let restore = Restore {
            release: waiting,
            restored: send,
        };
        let (shown, visible) = mpsc::channel();
        let first = move |_: &CancelToken, _: CaretWatch| {
            let _held = &restore;
            shown.send(()).unwrap();
            Some(CaretSample {
                caret: CaretUpdate::Native,
                focus: TargetFocus::Ready,
            })
        };
        let (control, guard) = press(&events);
        {
            let _tracking = feedback.start(Some(first), &control, &events).unwrap();
            visible.recv_timeout(TIMEOUT).unwrap();
            control.request_recording_stop();
        }
        drop(guard);

        let (control, guard) = press(&events);
        let second = |_: &CancelToken, _: CaretWatch| None;
        {
            let _tracking = feedback.start(Some(second), &control, &events).unwrap();
            control.request_recording_stop();
        }
        drop(guard);

        let (send, order) = mpsc::channel();
        let latest = move |_: &CancelToken, _: CaretWatch| {
            send.send(restored.try_recv()).unwrap();
            Some(CaretSample {
                caret: CaretUpdate::Native,
                focus: TargetFocus::Ready,
            })
        };
        let (control, _guard) = press(&events);
        {
            let _tracking = feedback.start(Some(latest), &control, &events).unwrap();
            release.send(()).unwrap();
            assert_eq!(order.recv_timeout(TIMEOUT).unwrap(), Ok(()));
            control.cancel();
        }
    }

    #[test]
    fn finishing_cancels_an_in_flight_caret_read_but_stopping_recording_does_not() {
        let feedback = Feedback::default();
        let events = DictationEventEmitter::unsubscribed();
        let (control, guard) = press(&events);
        let (entered, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let sample = move |cancel: &CancelToken, _: CaretWatch| {
            entered.send(cancel.clone()).unwrap();
            stalled.recv_timeout(TIMEOUT).unwrap();
            None
        };
        let tracking = feedback.start(Some(sample), &control, &events).unwrap();
        let read = reading.recv_timeout(TIMEOUT).unwrap();
        control.request_recording_stop();
        drop(guard);
        assert!(!read.is_cancelled());
        drop(tracking);
        assert!(control.finish());
        assert!(read.is_cancelled());
        assert!(!control.should_stop());
        release.send(()).unwrap();
    }

    #[test]
    fn a_stalled_read_does_not_hold_delivery_or_replay_finished_presses() {
        let feedback = Feedback::default();
        let (send, frames) = mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let DictationEvent::RecordingCaret { .. } = event {
                send.send(()).unwrap();
            }
        });
        let (entered, reading) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let read = move |_: &CancelToken, _: CaretWatch| {
            entered.send(()).unwrap();
            stalled.recv_timeout(TIMEOUT).unwrap();
            Some(CaretSample {
                caret: CaretUpdate::Overlay(Some(CARET)),
                focus: TargetFocus::Ready,
            })
        };
        let (control, guard) = press(&events);
        {
            let tracking = feedback.start(Some(read), &control, &events).unwrap();
            reading.recv_timeout(TIMEOUT).unwrap();
            for _ in 0..10 {
                tracking.posted();
            }
            control.request_recording_stop();
        }
        drop(guard);
        let (sampled, samples) = mpsc::channel();
        for _ in 0..2 {
            let (control, _guard) = press(&events);
            let sampled = sampled.clone();
            let sample = move |_: &CancelToken, _: CaretWatch| {
                sampled.send(()).unwrap();
                None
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
    }

    #[test]
    fn idle_carets_refresh_before_expiry_and_missing_carets_hide_once() {
        let mut overlay = Overlay::default();
        let start = Instant::now();
        let caret = Some(CARET);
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
        let first = CARET;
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
                ..CARET
            };
            assert!(overlay.observe(Some(caret), now, PACER_POLL));
            assert!(overlay.delay > PACER_POLL);
            let until = now + overlay.delay;
            assert_eq!(overlay.after_post(now, now, until), until);
            now += overlay.delay;
        }
        assert_eq!(overlay.delay, REFRESH);
    }

    #[test]
    fn a_late_return_watch_resumes_without_a_recording_cursor_even_after_stop() {
        for stopped in [false, true] {
            let feedback = Feedback::default();
            let events = DictationEventEmitter::unsubscribed();
            let (control, _guard) = press(&events);
            let (entered, reads) = mpsc::channel();
            let (send, updates) = mpsc::channel();
            let sample = move |_: &CancelToken, watch: CaretWatch| {
                entered.send(watch).unwrap();
                let focus = match watch {
                    CaretWatch::RecordingOnly | CaretWatch::Paused => TargetFocus::Unknown,
                    _ => updates.recv_timeout(TIMEOUT).unwrap()?,
                };
                Some(CaretSample {
                    caret: CaretUpdate::Unavailable,
                    focus,
                })
            };
            let tracking = feedback.start(Some(sample), &control, &events).unwrap();
            assert_eq!(
                reads.recv_timeout(TIMEOUT).unwrap(),
                CaretWatch::RecordingOnly
            );
            let watch = if stopped {
                control.request_recording_stop();
                assert_eq!(reads.recv_timeout(TIMEOUT).unwrap(), CaretWatch::Paused);
                CaretWatch::FocusOnly
            } else {
                CaretWatch::RecordingAndFocus
            };
            let _armed =
                control.arm_return(crate::dictation::testing::TYPED_PROCESS, TargetFocus::Ready);
            assert_eq!(reads.recv_timeout(TIMEOUT).unwrap(), watch);
            send.send(Some(TargetFocus::Blocked)).unwrap();
            assert_eq!(reads.recv_timeout(TIMEOUT).unwrap(), watch);
            assert!(!control.take_return());
            send.send(Some(TargetFocus::Ready)).unwrap();
            assert_eq!(reads.recv_timeout(TIMEOUT).unwrap(), watch);
            assert!(control.take_return());
            drop(tracking);
            send.send(None).unwrap();
        }
    }

    #[test]
    fn stopping_an_unarmed_watch_restores_the_cursor_and_disconnection_ends_it() {
        let feedback = Feedback::default();
        let events = DictationEventEmitter::unsubscribed();
        let (control, _guard) = press(&events);
        let (entered, reads) = mpsc::channel();
        let sample = move |_: &CancelToken, watch: CaretWatch| {
            entered.send(watch).unwrap();
            Some(CaretSample {
                caret: CaretUpdate::Native,
                focus: TargetFocus::Ready,
            })
        };
        let tracking = feedback.start(Some(sample), &control, &events).unwrap();
        assert_eq!(
            reads.recv_timeout(TIMEOUT).unwrap(),
            CaretWatch::RecordingOnly
        );
        control.request_recording_stop();
        assert_eq!(reads.recv_timeout(TIMEOUT).unwrap(), CaretWatch::Paused);
        tracking.posted();
        drop(tracking);
        assert_eq!(
            reads.recv_timeout(TIMEOUT),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[test]
    fn focus_updates_block_and_unblock_return_including_after_recording_stops() {
        let feedback = Feedback::default();
        let events = DictationEventEmitter::unsubscribed();
        let (control, _guard) = press(&events);
        let armed =
            control.arm_return(crate::dictation::testing::TYPED_PROCESS, TargetFocus::Ready);
        let active = ActiveDictation::new(Arc::clone(&control));

        let (send, updates) = mpsc::channel();
        let (entered, ready) = mpsc::channel();
        let sample = move |_: &CancelToken, watch: CaretWatch| {
            entered.send(watch).unwrap();
            updates.recv_timeout(TIMEOUT).unwrap()
        };
        let _tracking = feedback.start(Some(sample), &control, &events).unwrap();

        let deliver = |caret, focus| {
            send.send(Some(CaretSample { caret, focus })).unwrap();
            ready.recv_timeout(TIMEOUT).unwrap()
        };

        assert_eq!(
            ready.recv_timeout(TIMEOUT).unwrap(),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(
            deliver(CaretUpdate::Native, TargetFocus::Blocked),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(active.target_process(), None);
        assert!(!active.take_return());

        assert_eq!(
            deliver(CaretUpdate::Native, TargetFocus::Unknown),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(active.target_process(), None);

        assert_eq!(
            deliver(CaretUpdate::Native, TargetFocus::Ready),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(
            active.target_process(),
            Some(crate::dictation::testing::TYPED_PROCESS)
        );

        armed.resume(TargetFocus::Ready);
        assert_eq!(
            deliver(CaretUpdate::Native, TargetFocus::Blocked),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(
            active.target_process(),
            Some(crate::dictation::testing::TYPED_PROCESS)
        );

        assert_eq!(
            deliver(CaretUpdate::Overlay(None), TargetFocus::Blocked),
            CaretWatch::RecordingAndFocus
        );
        assert_eq!(active.target_process(), None);

        control.request_recording_stop();
        assert_eq!(
            deliver(CaretUpdate::Unavailable, TargetFocus::Ready),
            CaretWatch::FocusOnly
        );
        assert_eq!(
            active.target_process(),
            Some(crate::dictation::testing::TYPED_PROCESS)
        );

        assert_eq!(
            deliver(CaretUpdate::Unavailable, TargetFocus::Blocked),
            CaretWatch::FocusOnly
        );
        assert_eq!(active.target_process(), None);

        drop(armed);
        send.send(None).unwrap();
    }
}
