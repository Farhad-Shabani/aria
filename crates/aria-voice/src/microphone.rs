//! Who may open the microphone.
//!
//! One operation records at a time. Nothing below enforces that: the capture
//! worker serves one recording per thread and would queue a second one
//! silently, so a press during an enrollment would wait without saying why.
//! Refusing it here is the honest answer, and the claim is released by drop
//! on every exit path.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use aria_kit::cancel::CancelToken;

#[cfg(test)]
use crate::dictation::DictationEventEmitter;
use crate::dictation::{ActiveDictation, ExecutionControl, RecordingId, StopMode};

const CANCELLATION_POLL: Duration = Duration::from_millis(5);

/// The one gate in front of the capture backend. Named for what it
/// does, not the device: `aria_kit::audio::Microphone` is the device.
pub struct Gate {
    holder: Mutex<Option<Holder>>,
    released: Condvar,
}

/// What is recording. A dictation is kept whole so a manual press can stop it.
enum Holder {
    Dictation(Arc<ExecutionControl>),
    /// Ends on its own terms: a stop names a recording, and an enrollment
    /// has none.
    Enrollment,
    /// A Return a phone or watch asked for after its text. It holds the
    /// gate without using the device, so no recording types under it. A stop
    /// has nothing to end.
    ReturnPress,
    TextEdit,
    Undo,
    HistoryRetry,
    /// Held only while the old speech model drops. A press meanwhile waits for
    /// the drop to finish.
    EngineSwap,
}

impl Holder {
    fn cancelled_dictation(&self) -> Option<Arc<ExecutionControl>> {
        match self {
            Self::Dictation(running) if running.is_cancelled() => Some(Arc::clone(running)),
            _ => None,
        }
    }

    fn keeps_press_waiting(&self, cancelled: Option<&Arc<ExecutionControl>>) -> bool {
        match self {
            Self::EngineSwap | Self::Undo => true,
            Self::Dictation(running) => cancelled.is_some_and(|first| Arc::ptr_eq(running, first)),
            _ => false,
        }
    }
}

/// What asking for the microphone on behalf of a dictation did.
pub(crate) enum Admitted {
    /// The microphone is this dictation's until the claim drops.
    Claimed(Claim),
    /// A dictation was recording, and this manual press ended it. No new
    /// dictation starts; the running one goes on to transcribe.
    StopAccepted,
    /// Something else is recording.
    Busy,
    Cancelled,
    TimedOut,
}

pub(crate) enum PushedAdmitted {
    Claimed(Claim),
    Busy,
    Cancelled,
    TimedOut,
}

impl Gate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            holder: Mutex::new(None),
            released: Condvar::new(),
        })
    }

    /// Admits a dictation, applying the rule that a manual press ends the one
    /// recording, even if silence would. The decision is made under the lock,
    /// so a dictation that ends mid-decision cannot have the next one stopped
    /// in its place.
    pub(crate) fn admit_dictation(
        self: &Arc<Self>,
        stop_mode: StopMode,
        control: Arc<ExecutionControl>,
    ) -> Admitted {
        let mut holder = self.hold();
        let cancelled = holder.as_ref().and_then(Holder::cancelled_dictation);
        let mut waited = false;
        loop {
            if control.is_cancelled() {
                return Admitted::Cancelled;
            }
            if control.deadline_expired() {
                return Admitted::TimedOut;
            }
            if !holder
                .as_ref()
                .is_some_and(|held| held.keeps_press_waiting(cancelled.as_ref()))
            {
                break;
            }
            waited = true;
            holder = self.wait_release(holder);
        }
        // A waiter must not toggle a different recording that won the slot.
        if waited && holder.is_some() {
            return Admitted::Busy;
        }
        match holder.as_ref() {
            Some(Holder::Dictation(running))
                if stop_mode == StopMode::Manual && running.request_recording_stop() =>
            {
                Admitted::StopAccepted
            }
            Some(_) => Admitted::Busy,
            None => {
                *holder = Some(Holder::Dictation(control));
                Admitted::Claimed(self.claim())
            }
        }
    }

    /// A dictation holds the gate past its recording, until its text is out.
    pub fn is_held(&self) -> bool {
        self.hold().is_some()
    }

    /// Admits an enrollment. `None` when something is already recording.
    pub fn admit_enrollment(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::Enrollment)
    }

    /// Admits a press whose audio a phone or watch pushes in as it records.
    /// Waits for engine swaps, undo and cancelled recordings to finish.
    /// A phone press never stops a keyboard recording. The reverse is allowed.
    pub(crate) fn admit_pushed(self: &Arc<Self>, control: Arc<ExecutionControl>) -> PushedAdmitted {
        let mut holder = self.hold();
        let cancelled = holder.as_ref().and_then(Holder::cancelled_dictation);
        loop {
            if control.is_cancelled() {
                return PushedAdmitted::Cancelled;
            }
            if control.deadline_expired() {
                return PushedAdmitted::TimedOut;
            }
            if !holder
                .as_ref()
                .is_some_and(|held| held.keeps_press_waiting(cancelled.as_ref()))
            {
                break;
            }
            holder = self.wait_release(holder);
        }
        if holder.is_some() {
            return PushedAdmitted::Busy;
        }
        *holder = Some(Holder::Dictation(control));
        PushedAdmitted::Claimed(self.claim())
    }

    /// Admits the Return a phone or watch asked for after its text, until
    /// the claim drops. `None` when something is already recording: the
    /// phone is told the Mac is busy, and the press at the keyboard wins.
    pub fn admit_return_press(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::ReturnPress)
    }

    pub fn admit_phone_text(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::TextEdit)
    }

    pub(crate) fn admit_undo(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::Undo)
    }

    /// Waits for whatever records to finish, then holds the gate, so a
    /// speech model never changes under a recording. `None` once `cancel`
    /// fires.
    pub fn admit_engine_swap(self: &Arc<Self>, cancel: &CancelToken) -> Option<Claim> {
        let mut holder = self.hold();
        while holder.is_some() {
            if cancel.is_cancelled() {
                return None;
            }
            holder = self.wait_release(holder);
        }
        if cancel.is_cancelled() {
            return None;
        }
        *holder = Some(Holder::EngineSwap);
        Some(self.claim())
    }

    pub fn try_admit_engine_swap(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::EngineSwap)
    }

    pub fn admit_history_retry(self: &Arc<Self>) -> Option<Claim> {
        self.try_admit(Holder::HistoryRetry)
    }

    /// Ends the named recording, which goes on to transcribe what it heard.
    /// False when it is not the one running, or is already stopping: a stop
    /// from one client must never land on another's press.
    pub(crate) fn stop_recording(&self, recording: RecordingId) -> bool {
        match self.hold().as_ref() {
            Some(Holder::Dictation(running)) if running.recording_id() == recording => {
                running.request_recording_stop()
            }
            Some(
                Holder::Dictation(_)
                | Holder::Enrollment
                | Holder::ReturnPress
                | Holder::TextEdit
                | Holder::Undo
                | Holder::HistoryRetry
                | Holder::EngineSwap,
            )
            | None => false,
        }
    }

    fn claim(self: &Arc<Self>) -> Claim {
        Claim {
            gate: Arc::clone(self),
        }
    }

    /// The dictation holding the microphone, if one does. Taken under the
    /// lock, which a key's tap waits on, so only for a moment.
    pub fn active_dictation(&self) -> Option<ActiveDictation> {
        match self.hold().as_ref() {
            Some(Holder::Dictation(running)) => Some(ActiveDictation::new(Arc::clone(running))),
            Some(
                Holder::Enrollment
                | Holder::ReturnPress
                | Holder::TextEdit
                | Holder::Undo
                | Holder::HistoryRetry
                | Holder::EngineSwap,
            )
            | None => None,
        }
    }

    fn try_admit(self: &Arc<Self>, candidate: Holder) -> Option<Claim> {
        let mut holder = self.hold();
        if holder.is_some() {
            return None;
        }
        *holder = Some(candidate);
        Some(self.claim())
    }

    fn wait_release<'a>(
        &self,
        holder: MutexGuard<'a, Option<Holder>>,
    ) -> MutexGuard<'a, Option<Holder>> {
        // Cancellation has no notification, so waiting must poll it.
        let (released, _) = self
            .released
            .wait_timeout(holder, CANCELLATION_POLL)
            .unwrap_or_else(|poisoned| {
                tracing::error!("the microphone lock was poisoned; recovering");
                poisoned.into_inner()
            });
        released
    }

    /// A panic while an operation held the lock leaves the state it was
    /// reading, not a poisoned daemon that can never record again.
    fn hold(&self) -> MutexGuard<'_, Option<Holder>> {
        self.holder.lock().unwrap_or_else(|poisoned| {
            tracing::error!("the microphone lock was poisoned; recovering");
            poisoned.into_inner()
        })
    }
}

/// The microphone, until this drops.
pub struct Claim {
    gate: Arc<Gate>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        *self.gate.hold() = None;
        self.gate.released.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::mpsc;
    use std::thread;

    use crate::dictation::testing::EDGE_WAIT;

    use super::*;

    fn control() -> Arc<ExecutionControl> {
        ExecutionControl::for_test()
    }

    #[test]
    fn an_engine_swap_waits_for_the_recording_then_holds_the_gate() {
        let gate = Gate::new();
        let Admitted::Claimed(recording) = gate.admit_dictation(StopMode::OnSilence, control())
        else {
            panic!("an idle microphone admits a dictation");
        };

        thread::scope(|scope| {
            let swap = scope.spawn(|| gate.admit_engine_swap(&CancelToken::never()));
            thread::sleep(Duration::from_millis(50));
            assert!(!swap.is_finished(), "the swap waits for the recording");
            drop(recording);
            let claim = swap.join().unwrap();
            assert!(claim.is_some());
            assert!(gate.admit_enrollment().is_none());
            let press = scope.spawn(|| gate.admit_dictation(StopMode::OnSilence, control()));
            thread::sleep(Duration::from_millis(50));
            assert!(!press.is_finished(), "a press waits for the swap to finish");
            drop(claim);
            assert!(matches!(press.join().unwrap(), Admitted::Claimed(_)));
        });
    }

    #[test]
    fn try_engine_swap_claims_only_an_idle_microphone() {
        let gate = Gate::new();
        let recording = gate.admit_enrollment().unwrap();
        assert!(gate.try_admit_engine_swap().is_none());
        drop(recording);

        let swap = gate.try_admit_engine_swap();
        assert!(swap.is_some());
        assert!(gate.try_admit_engine_swap().is_none());
        drop(swap);
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn a_press_cancelled_during_an_engine_swap_does_not_claim_the_microphone() {
        let gate = Gate::new();
        let swap = gate.try_admit_engine_swap().unwrap();
        let cancellation = CancelToken::new();
        let next = ExecutionControl::for_test_with_cancellation(cancellation.clone());

        thread::scope(|scope| {
            let waiting = scope.spawn(|| gate.admit_dictation(StopMode::Manual, next));
            thread::sleep(Duration::from_millis(30));
            assert!(!waiting.is_finished());
            cancellation.cancel();
            assert!(matches!(waiting.join().unwrap(), Admitted::Cancelled));
        });

        drop(swap);
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn a_pushed_press_waits_for_an_engine_swap() {
        let gate = Gate::new();
        let swap = gate.try_admit_engine_swap().unwrap();

        thread::scope(|scope| {
            let pushed = scope.spawn(|| gate.admit_pushed(control()));
            thread::sleep(Duration::from_millis(30));
            assert!(!pushed.is_finished());
            drop(swap);
            assert!(matches!(pushed.join().unwrap(), PushedAdmitted::Claimed(_)));
        });
    }

    #[test]
    fn a_pushed_press_cancelled_during_an_engine_swap_returns_cancelled() {
        let gate = Gate::new();
        let swap = gate.try_admit_engine_swap().unwrap();
        let cancellation = CancelToken::new();
        let next = ExecutionControl::for_test_with_cancellation(cancellation.clone());

        thread::scope(|scope| {
            let pushed = scope.spawn(|| gate.admit_pushed(next));
            thread::sleep(Duration::from_millis(30));
            assert!(!pushed.is_finished());
            cancellation.cancel();
            drop(swap);
            assert!(matches!(pushed.join().unwrap(), PushedAdmitted::Cancelled));
        });
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn a_cancelled_engine_swap_leaves_the_recording_alone() {
        let gate = Gate::new();
        let _recording = gate.admit_enrollment().unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();

        assert!(gate.admit_engine_swap(&cancel).is_none());
        assert!(
            gate.admit_return_press().is_none(),
            "the enrollment still holds the gate"
        );
    }

    #[test]
    fn a_pushed_press_never_takes_a_busy_microphone() {
        let gate = Gate::new();
        let Admitted::Claimed(press) = gate.admit_dictation(StopMode::Manual, control()) else {
            panic!("an idle microphone admits a dictation");
        };
        assert!(matches!(gate.admit_pushed(control()), PushedAdmitted::Busy));
        drop(press);
        assert!(matches!(
            gate.admit_pushed(control()),
            PushedAdmitted::Claimed(_)
        ));
    }

    #[test]
    fn the_keyboard_stops_a_pushed_press() {
        let gate = Gate::new();
        let pushed = control();
        let PushedAdmitted::Claimed(_claim) = gate.admit_pushed(Arc::clone(&pushed)) else {
            panic!("an idle microphone admits a pushed press");
        };
        let _recording = pushed
            .start_recording(
                aria_settings::DeliveryMode::Streaming,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            )
            .unwrap();

        assert!(gate.active_dictation().is_some(), "Escape reaches it");
        assert!(matches!(
            gate.admit_dictation(StopMode::Manual, control()),
            Admitted::StopAccepted
        ));
    }

    #[test]
    fn an_idle_microphone_admits_a_dictation() {
        let gate = Gate::new();
        assert!(matches!(
            gate.admit_dictation(StopMode::OnSilence, control()),
            Admitted::Claimed(_)
        ));
    }

    fn cancelling(gate: &Arc<Gate>) -> (Admitted, mpsc::Receiver<thread::ThreadId>) {
        let cancellation = CancelToken::new();
        let (observed, checking) = mpsc::channel();
        let running = ExecutionControl::for_test_with_cancellation(CancelToken::from_fn({
            let cancellation = cancellation.clone();
            move || {
                let cancelled = cancellation.is_cancelled();
                if cancelled {
                    let _ = observed.send(thread::current().id());
                }
                cancelled
            }
        }));
        let first = gate.admit_dictation(StopMode::Manual, running);
        assert!(matches!(first, Admitted::Claimed(_)));
        cancellation.cancel();
        (first, checking)
    }

    #[test]
    fn a_pushed_press_waits_for_the_cancelled_dictation_to_release_its_claim() {
        let gate = Gate::new();
        let (first, checking) = cancelling(&gate);
        thread::scope(|scope| {
            let pushed = scope.spawn(|| gate.admit_pushed(control()));
            checking.recv_timeout(EDGE_WAIT).unwrap();
            drop(first);
            assert!(matches!(pushed.join().unwrap(), PushedAdmitted::Claimed(_)));
        });
    }

    #[test]
    fn competing_waiters_do_not_stop_the_recording_that_wins() {
        let gate = Gate::new();
        let (first, checking) = cancelling(&gate);
        let controls = [control(), control()];
        let _recordings: Vec<_> = controls
            .iter()
            .map(|control| {
                control
                    .start_recording(
                        aria_settings::DeliveryMode::Complete,
                        crate::dictation::TranscriptRoute::Deliver,
                        &DictationEventEmitter::unsubscribed(),
                    )
                    .unwrap()
            })
            .collect();

        thread::scope(|scope| {
            let waiting: Vec<_> = controls
                .iter()
                .map(|control| {
                    scope.spawn(|| gate.admit_dictation(StopMode::Manual, Arc::clone(control)))
                })
                .collect();
            let mut observed = HashSet::new();
            while observed.len() < waiting.len() {
                observed.insert(checking.recv_timeout(EDGE_WAIT).unwrap());
            }
            thread::sleep(Duration::from_millis(350));
            drop(first);
            let outcomes: Vec<_> = waiting
                .into_iter()
                .map(|waiter| waiter.join().unwrap())
                .collect();
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|outcome| matches!(outcome, Admitted::Claimed(_)))
                    .count(),
                1
            );
            assert_eq!(
                outcomes
                    .iter()
                    .filter(|outcome| matches!(outcome, Admitted::Busy))
                    .count(),
                1
            );
            for control in &controls {
                assert!(
                    control.request_recording_stop(),
                    "neither waiter stops the other's recording"
                );
            }
        });
    }

    #[test]
    fn a_waiter_cancelled_during_cleanup_never_claims_the_microphone() {
        let gate = Gate::new();
        let (first, checking) = cancelling(&gate);
        let cancellation = CancelToken::new();
        let next = ExecutionControl::for_test_with_cancellation(cancellation.clone());
        thread::scope(|scope| {
            let waiting = scope.spawn(|| gate.admit_dictation(StopMode::Manual, next));
            checking.recv_timeout(EDGE_WAIT).unwrap();
            cancellation.cancel();
            assert!(matches!(waiting.join().unwrap(), Admitted::Cancelled));
            assert!(gate.admit_enrollment().is_none());
        });
        drop(first);
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn history_retry_excludes_recording_and_releases_on_drop() {
        let gate = Gate::new();
        let retry = gate.admit_history_retry().unwrap();
        assert!(gate.admit_history_retry().is_none());
        assert!(gate.admit_return_press().is_none());
        assert!(gate.admit_enrollment().is_none());
        assert!(matches!(
            gate.admit_dictation(StopMode::Manual, control()),
            Admitted::Busy
        ));
        assert!(!gate.stop_recording(RecordingId(0)));
        drop(retry);
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn a_claim_releases_the_microphone_when_it_drops() {
        let gate = Gate::new();
        drop(gate.admit_dictation(StopMode::OnSilence, control()));
        assert!(gate.admit_enrollment().is_some());
    }

    #[test]
    fn an_enrollment_keeps_a_press_out() {
        let gate = Gate::new();
        let _enrolling = gate.admit_enrollment().expect("the microphone is idle");
        assert!(matches!(
            gate.admit_dictation(StopMode::OnSilence, control()),
            Admitted::Busy
        ));
    }

    #[test]
    fn a_dictation_keeps_an_enrollment_out() {
        let gate = Gate::new();
        let _dictating = gate.admit_dictation(StopMode::OnSilence, control());
        assert!(gate.admit_enrollment().is_none());
    }

    #[test]
    fn two_enrollments_do_not_overlap() {
        let gate = Gate::new();
        let _first = gate.admit_enrollment().expect("the microphone is idle");
        assert!(gate.admit_enrollment().is_none());
    }

    #[test]
    fn a_manual_press_stops_any_recording_and_then_starts_none_while_it_transcribes() {
        let gate = Gate::new();
        let (running, _recording) = recording();
        let _dictating = gate.admit_dictation(StopMode::OnSilence, running);
        let press = || gate.admit_dictation(StopMode::Manual, control());

        assert!(matches!(press(), Admitted::StopAccepted));
        assert!(matches!(press(), Admitted::Busy));
    }

    fn recording() -> (Arc<ExecutionControl>, impl Sized) {
        let dictation = control();
        let recording = dictation
            .start_recording(
                aria_settings::DeliveryMode::Streaming,
                crate::dictation::TranscriptRoute::Deliver,
                &DictationEventEmitter::unsubscribed(),
            )
            .expect("recording starts");
        (dictation, recording)
    }

    #[test]
    fn a_key_sees_only_the_dictation_holding_the_microphone() {
        let gate = Gate::new();
        assert!(gate.active_dictation().is_none(), "nothing records");

        let enrolling = gate.admit_enrollment().expect("an idle microphone admits");
        assert!(
            gate.active_dictation().is_none(),
            "an enrollment is no dictation"
        );
        drop(enrolling);

        let dictation = control();
        let _dictating = gate.admit_dictation(StopMode::Manual, Arc::clone(&dictation));
        assert!(gate.active_dictation().is_some(), "a dictation holds it");
    }

    #[test]
    fn a_stale_look_never_stops_the_next_dictation() {
        let gate = Gate::new();
        let (first, _first_recording) = recording();
        let Admitted::Claimed(claim) = gate.admit_dictation(StopMode::Manual, first) else {
            panic!("an idle microphone admits a dictation");
        };
        let stale = gate.active_dictation().unwrap();
        drop(claim);
        let (second, _second_recording) = recording();
        let _dictating = gate.admit_dictation(StopMode::Manual, second);

        stale.stop_recording();

        assert!(
            gate.active_dictation().unwrap().is_recording(),
            "the stop landed on its own dictation"
        );
    }

    /// A phone that walks out of range mid-upload drops its session, and
    /// nothing runs afterwards to tidy up. Without the drop, every later
    /// press is refused with no way back.
    #[test]
    fn a_return_press_holds_the_microphone_until_its_claim_drops() {
        let gate = Gate::new();

        let pressing = gate.admit_return_press().expect("the microphone is idle");
        assert!(gate.admit_return_press().is_none(), "one at a time");
        assert!(matches!(
            gate.admit_dictation(StopMode::Manual, control()),
            Admitted::Busy
        ));

        drop(pressing);

        assert!(
            gate.admit_return_press().is_some(),
            "a dropped claim releases"
        );
    }

    #[test]
    fn phone_text_holds_the_microphone_until_its_claim_drops() {
        let gate = Gate::new();

        let typing = gate.admit_phone_text().expect("the microphone is idle");
        assert!(gate.admit_phone_text().is_none(), "one at a time");
        assert!(matches!(
            gate.admit_dictation(StopMode::Manual, control()),
            Admitted::Busy
        ));

        drop(typing);

        assert!(
            gate.admit_phone_text().is_some(),
            "a dropped claim releases"
        );
    }

    #[test]
    fn undo_and_new_delivery_exclude_each_other() {
        let gate = Gate::new();
        let typing = gate.admit_phone_text().unwrap();
        assert!(gate.admit_undo().is_none());
        drop(typing);

        let removing = gate.admit_undo().unwrap();
        assert!(gate.admit_phone_text().is_none());
        assert!(gate.admit_return_press().is_none());
        thread::scope(|scope| {
            let press = scope.spawn(|| gate.admit_dictation(StopMode::Manual, control()));
            thread::sleep(Duration::from_millis(50));
            assert!(!press.is_finished(), "a press waits for the removal");
            drop(removing);
            assert!(matches!(press.join().unwrap(), Admitted::Claimed(_)));
        });

        let removing = gate.admit_undo().unwrap();
        thread::scope(|scope| {
            let press = scope.spawn(|| gate.admit_pushed(control()));
            thread::sleep(Duration::from_millis(50));
            assert!(!press.is_finished(), "a phone's press waits too");
            drop(removing);
            assert!(matches!(press.join().unwrap(), PushedAdmitted::Claimed(_)));
        });

        assert!(gate.admit_phone_text().is_some());
    }

    #[test]
    fn a_stop_does_not_end_a_return_press() {
        let gate = Gate::new();
        let _pressing = gate.admit_return_press().expect("the microphone is idle");

        assert!(!gate.stop_recording(RecordingId(0)));
    }

    #[test]
    fn stopping_with_nothing_recording_says_so() {
        let gate = Gate::new();

        assert!(!gate.stop_recording(RecordingId(1)));
    }

    #[test]
    fn a_stop_does_not_end_an_enrollment() {
        let gate = Gate::new();
        let _enrolling = gate.admit_enrollment().expect("the microphone is idle");

        assert!(!gate.stop_recording(RecordingId(0)));
    }

    #[test]
    fn a_stop_names_the_recording_it_ends() {
        let gate = Gate::new();
        let (running, _recording) = recording();
        let _dictating = gate.admit_dictation(StopMode::OnSilence, Arc::clone(&running));

        assert!(!gate.stop_recording(RecordingId(7)));
        assert!(gate.stop_recording(running.recording_id()));
    }
}
