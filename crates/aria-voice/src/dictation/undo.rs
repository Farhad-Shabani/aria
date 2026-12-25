use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use aria_platform::delivery::{Deselect, DictationUndo, OutputMode, UndoOutcome};

use super::{
    DictationEventEmitter, DictationSettings, DictationStage, EscapeRule, ExecutionControl,
    RecordingId,
};
use crate::microphone::{Claim, Gate};

#[derive(Default)]
pub(super) struct UndoTracker {
    // Fast-paths idle input tap events without locking the slot.
    active: AtomicBool,
    current: Mutex<Option<Arc<Undo>>>,
    // Outlives its press: the person can come back to the field much later.
    deselect: Arc<Mutex<Option<Deselect>>>,
}

impl UndoTracker {
    pub(super) fn start(
        &self,
        control: &ExecutionControl,
        settings: &DictationSettings,
        claim: &Arc<Claim>,
        gate: &Arc<Gate>,
    ) {
        let mut current = lock(&self.current);
        if let Some(previous) = current.take() {
            previous.discard();
        }
        if control.escape == EscapeRule::Cancels
            && settings.route.delivers()
            && settings.output_mode != OutputMode::Copy
        {
            let undo = control.undo.get_or_init(|| {
                Arc::new(Undo {
                    claim: Arc::downgrade(claim),
                    gate: Arc::downgrade(gate),
                    insertion: DictationUndo::default(),
                    inserted: AtomicBool::new(false),
                    stage: Mutex::new(Stage::Typing),
                    deselect: Arc::clone(&self.deselect),
                })
            });
            *current = Some(Arc::clone(undo));
            self.active.store(true, Ordering::Release);
        } else {
            self.active.store(false, Ordering::Release);
        }
    }

    pub(super) fn current(&self) -> Option<Arc<Undo>> {
        if !self.active.load(Ordering::Acquire) {
            return None;
        }
        let mut current = lock(&self.current);
        if current
            .as_ref()
            .is_some_and(|undo| matches!(*lock(&undo.stage), Stage::Spent))
        {
            *current = None;
        }
        if current.is_none() {
            self.active.store(false, Ordering::Release);
        }
        current.clone()
    }

    // A press that stops the current recording must preserve its undo.
    pub(super) fn cut_short(&self) {
        if let Some(undo) = self.current() {
            undo.interrupt();
        }
    }

    pub(super) fn take_deselect(&self) -> Option<Deselect> {
        lock(&self.deselect).take()
    }
}

pub struct Undo {
    claim: Weak<Claim>,
    gate: Weak<Gate>,
    insertion: DictationUndo,
    // An editor can accept words even when it can't verify them for removal.
    inserted: AtomicBool,
    stage: Mutex<Stage>,
    deselect: Arc<Mutex<Option<Deselect>>>,
}

impl std::fmt::Debug for Undo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Undo").finish_non_exhaustive()
    }
}

struct Report {
    id: RecordingId,
    events: DictationEventEmitter,
}

enum Stage {
    Typing,
    // A manual edit invalidated removal while dictating; a later undo
    // request still reports refusal rather than staying silent.
    TypingInvalidated,
    Cancelling,
    Cancelled(Report),
    // Only the delivery thread knows when the insertion includes the closing space.
    Pending,
    Removing,
    Spent,
}

pub struct UndoRemoval {
    undo: Arc<Undo>,
    report: Report,
    _claim: Arc<Claim>,
}

impl UndoRemoval {
    pub fn run(self) {
        self.undo.remove(self.report);
    }
}

impl Undo {
    pub(super) fn insertion(&self) -> &DictationUndo {
        &self.insertion
    }

    pub(super) fn inserted(&self) {
        self.inserted.store(true, Ordering::Relaxed);
    }

    pub(super) fn cancel(&self, control: &ExecutionControl) -> bool {
        let mut stage = lock(&self.stage);
        if !control.cancel() {
            return false;
        }
        if matches!(*stage, Stage::Typing | Stage::TypingInvalidated) {
            *stage = Stage::Cancelling;
        }
        true
    }

    pub fn discard(&self) {
        // The input tap stops asking a spent undo, so the words must be kept
        // before a key can pass.
        self.insertion.discard();
        *lock(&self.stage) = Stage::Spent;
    }

    pub fn interrupt(&self) {
        let mut stage = lock(&self.stage);
        match *stage {
            Stage::Typing | Stage::TypingInvalidated => return,
            Stage::Pending => {}
            _ => *stage = Stage::Spent,
        }
        self.insertion.discard();
    }

    pub fn edited(&self) {
        self.insertion.discard();
        let mut stage = lock(&self.stage);
        match *stage {
            Stage::Typing | Stage::TypingInvalidated => *stage = Stage::TypingInvalidated,
            _ => *stage = Stage::Spent,
        }
    }

    pub fn before_passing(&self) {
        if self.insertion.before_passing() {
            self.edited();
        }
    }

    pub(super) fn cancelled(&self, id: RecordingId, events: &DictationEventEmitter) {
        if !self.inserted.load(Ordering::Relaxed) {
            return self.discard();
        }
        let report = Report {
            id,
            events: events.clone(),
        };
        let mut stage = lock(&self.stage);
        match *stage {
            Stage::Typing | Stage::TypingInvalidated => {
                *stage = Stage::Spent;
                self.insertion.discard();
            }
            Stage::Cancelling => *stage = Stage::Cancelled(report),
            Stage::Pending => {
                *stage = Stage::Removing;
                drop(stage);
                self.remove(report);
            }
            Stage::Cancelled(_) | Stage::Removing | Stage::Spent => {}
        }
    }

    fn remove(&self, Report { id, events }: Report) {
        let outcome = self.insertion.undo();
        self.discard();
        let gate = Weak::clone(&self.gate);
        self.insertion
            .deselect_on_refocus(&mut lock(&self.deselect), move || {
                gate.upgrade()?.admit_undo()
            });
        events.emit(match outcome {
            UndoOutcome::Removed => DictationStage::Undone { id },
            UndoOutcome::Unconfirmed | UndoOutcome::Refused => DictationStage::UndoRefused { id },
        });
    }

    pub fn request_undo(self: &Arc<Self>) -> Option<UndoRemoval> {
        let mut stage = lock(&self.stage);
        match *stage {
            Stage::Cancelling => {
                *stage = Stage::Pending;
                return None;
            }
            Stage::Cancelled(_) => {}
            _ => return None,
        }
        // The hold can outlast cancellation. Keep the original claim if it
        // still exists, or exclude new deliveries before touching the field.
        let claim = self
            .claim
            .upgrade()
            .or_else(|| self.gate.upgrade()?.admit_undo().map(Arc::new));
        let Some(claim) = claim else {
            *stage = Stage::Spent;
            self.insertion.discard();
            return None;
        };
        let Stage::Cancelled(report) = std::mem::replace(&mut *stage, Stage::Removing) else {
            unreachable!()
        };
        Some(UndoRemoval {
            undo: Arc::clone(self),
            report,
            _claim: claim,
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dictation::testing::{CallLog, settings};
    use crate::dictation::{ActiveDictation, StopMode, TranscriptSink, Utterance};
    use crate::microphone::Admitted;
    use aria_kit::cancel::CancelToken;
    use aria_settings::DeliveryMode;
    use std::time::Duration;

    fn start(
        tracker: &UndoTracker,
        gate: &Arc<Gate>,
        escape: EscapeRule,
        output: OutputMode,
    ) -> (Arc<ExecutionControl>, Arc<Claim>) {
        let control =
            ExecutionControl::for_test_lasting(escape, CancelToken::new(), Duration::from_secs(2));
        let Admitted::Claimed(claim) = gate.admit_dictation(StopMode::Manual, control.clone())
        else {
            panic!("dictation refused");
        };
        let claim = Arc::new(claim);
        tracker.start(
            &control,
            &settings(DeliveryMode::Streaming, output),
            &claim,
            gate,
        );
        (control, claim)
    }

    fn draft(undo: &Undo) -> Arc<Mutex<String>> {
        let field = Arc::new(Mutex::new("Draft: words".to_owned()));
        undo.insertion.record_test_insertion(field.clone(), "words");
        field
    }

    #[test]
    fn releasing_escape_before_the_threshold_keeps_the_words() {
        let tracker = UndoTracker::default();
        let gate = Gate::new();
        let (control, _claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
        let dictation = ActiveDictation::new(control);
        let undo = tracker.current().unwrap();
        let field = draft(&undo);
        undo.inserted();
        assert!(dictation.take_escape());
        assert!(dictation.is_ending());
        assert!(!dictation.take_escape());
        undo.interrupt();
        let (events, stages) = outcomes();
        undo.cancelled(RecordingId(1), &events);
        assert!(undo.request_undo().is_none());
        assert!(stages.try_recv().is_err());
        assert!(tracker.current().is_none());
        assert_eq!(&*lock(&field), "Draft: words");
    }

    #[test]
    fn an_unsupported_editor_reports_kept_text_only_if_it_received_words() {
        for inserted in [false, true] {
            let tracker = UndoTracker::default();
            let gate = Gate::new();
            let (control, _claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
            let undo = tracker.current().unwrap();
            undo.insertion.discard();
            let mut cursor = CallLog::default().cursor();
            cursor
                .dictation_started(
                    &settings(DeliveryMode::Streaming, OutputMode::Insert),
                    &control,
                )
                .unwrap();
            if inserted {
                cursor.segment(Utterance::anonymous("two words")).unwrap();
            }
            assert!(ActiveDictation::new(control).take_escape());
            cursor.dictation_finished(Err(&super::super::DictationError::Cancelled));
            let (events, stages) = outcomes();
            undo.cancelled(RecordingId(7), &events);
            if let Some(undo) = tracker.current()
                && let Some(removal) = undo.request_undo()
            {
                removal.run();
            }
            let expected = inserted.then_some(DictationStage::UndoRefused { id: RecordingId(7) });
            assert_eq!(stages.try_recv().ok(), expected);
            assert!(tracker.current().is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_finished_undo_still_holds_keys_until_its_words_are_kept() {
        let input_method = aria_platform::delivery::InputMethod::default();
        let attachment = input_method.attach();
        attachment.set_holds_keys(true);
        let tracker = UndoTracker::default();
        let gate = Gate::new();
        let (_control, _claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
        let undo = tracker.current().unwrap();
        undo.insertion.mark_test_words(&input_method);

        std::thread::scope(|scope| {
            scope.spawn(|| undo.discard());
            std::thread::sleep(Duration::from_millis(50));
            assert!(tracker.current().is_some(), "a key passed over marked text");
            drop(attachment);
        });
        assert!(tracker.current().is_none());
    }

    fn outcomes() -> (
        DictationEventEmitter,
        std::sync::mpsc::Receiver<DictationStage>,
    ) {
        let (sender, stages) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Stage(stage) = event {
                sender.send(stage).unwrap();
            }
        });
        (events, stages)
    }

    #[test]
    fn editing_before_cancellation_keeps_the_whole_draft() {
        let tracker = UndoTracker::default();
        let gate = Gate::new();
        let (control, _claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
        let undo = tracker.current().unwrap();
        let field = Arc::new(Mutex::new("my draft".to_owned()));
        undo.insertion.record_test_insertion(field.clone(), "draft");
        undo.inserted();
        undo.edited();
        assert!(ActiveDictation::new(control).take_escape());
        let (events, stages) = outcomes();
        assert!(tracker.current().unwrap().request_undo().is_none());
        undo.cancelled(RecordingId(9), &events);
        assert_eq!(&*lock(&field), "my draft");
        assert_eq!(
            stages.try_recv().unwrap(),
            DictationStage::UndoRefused { id: RecordingId(9) }
        );
    }

    #[test]
    fn copy_and_client_owned_escape_never_track_text() {
        let tracker = UndoTracker::default();
        let gate = Gate::new();
        for (escape, output) in [
            (EscapeRule::Passes, OutputMode::Insert),
            (EscapeRule::Cancels, OutputMode::Copy),
        ] {
            let (control, _claim) = start(&tracker, &gate, escape, output);
            assert!(control.undo.get().is_none());
            assert!(tracker.current().is_none());
        }
    }

    #[test]
    fn held_escape_removes_the_final_post_with_or_without_pending_cleanup() {
        for pending in [false, true] {
            let gate = Gate::new();
            let tracker = UndoTracker::default();
            let (control, claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
            let undo = tracker.current().unwrap();
            let field = Arc::new(Mutex::new("Draft: words ".to_owned()));
            assert!(ActiveDictation::new(control).take_escape());
            if pending {
                assert!(undo.request_undo().is_none());
            }
            undo.insertion
                .record_test_insertion(field.clone(), "words ");
            undo.inserted();
            let (events, stages) = outcomes();
            undo.cancelled(RecordingId(19), &events);
            drop(claim);
            if !pending {
                let removal = undo.request_undo().expect("the final post is ready");
                assert!(gate.admit_phone_text().is_none());
                removal.run();
            }
            assert_eq!(&*lock(&field), "Draft: ");
            assert_eq!(
                stages.try_recv().unwrap(),
                DictationStage::Undone {
                    id: RecordingId(19)
                }
            );
            assert!(stages.try_recv().is_err());
            assert!(gate.admit_phone_text().is_some());
            assert!(tracker.current().is_none());
        }
    }

    #[test]
    fn a_later_delivery_prevents_a_pending_hold_from_editing() {
        let gate = Gate::new();
        let tracker = UndoTracker::default();
        let (control, claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
        let undo = tracker.current().unwrap();
        let field = draft(&undo);
        assert!(ActiveDictation::new(control).take_escape());
        undo.inserted();
        undo.cancelled(RecordingId(1), &DictationEventEmitter::unsubscribed());
        drop(claim);
        let _typing = gate.admit_phone_text().unwrap();
        assert!(undo.request_undo().is_none());
        assert!(tracker.current().is_none());
        assert_eq!(&*lock(&field), "Draft: words");
    }

    #[test]
    fn a_new_press_refuses_a_pending_undo_even_if_the_post_finishes_later() {
        for posted in [false, true] {
            let gate = Gate::new();
            let tracker = UndoTracker::default();
            let (control, _claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
            let undo = tracker.current().unwrap();
            let field = draft(&undo);
            if posted {
                undo.inserted();
            }
            assert!(ActiveDictation::new(control).take_escape());
            assert!(undo.request_undo().is_none());
            tracker.cut_short();
            if !posted {
                undo.inserted();
            }
            let (events, stages) = outcomes();
            undo.cancelled(RecordingId(3), &events);
            assert_eq!(&*lock(&field), "Draft: words");
            assert_eq!(
                stages.try_recv().unwrap(),
                DictationStage::UndoRefused { id: RecordingId(3) }
            );
            assert!(stages.try_recv().is_err());
            assert!(tracker.current().is_none());
        }
    }

    #[test]
    fn a_new_press_cuts_a_removal_short_but_never_a_running_dictation() {
        let gate = Gate::new();
        let tracker = UndoTracker::default();
        let (control, claim) = start(&tracker, &gate, EscapeRule::Cancels, OutputMode::Insert);
        let undo = tracker.current().unwrap();
        let field = draft(&undo);
        undo.inserted();
        tracker.cut_short();
        assert!(tracker.current().is_some(), "a stop press keeps undo");

        assert!(ActiveDictation::new(control).take_escape());
        let (events, stages) = outcomes();
        undo.cancelled(RecordingId(3), &events);
        drop(claim);
        let removal = undo.request_undo().unwrap();
        tracker.cut_short();
        removal.run();
        assert_eq!(&*lock(&field), "Draft: words");
        assert_eq!(
            stages.try_recv().unwrap(),
            DictationStage::UndoRefused { id: RecordingId(3) }
        );
    }
}
