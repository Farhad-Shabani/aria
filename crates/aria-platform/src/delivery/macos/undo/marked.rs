//! Dictated words an app shows as marked text until they are kept or removed.
//!
//! The delivery thread adds words, the input tap keeps them before a key
//! passes, and an undo removes them, so each may find another at work.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use super::super::input_method::{
    ANSWER_BUDGET, Answer, Composition, CompositionEnd, CompositionOutcome,
};
use crate::delivery::UndoOutcome;

const KEEP_BUDGET: Duration = Duration::from_secs(1);
// A stalled editor must not end the dictation. Only typing waits this long.
const STALL_BUDGET: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(in crate::delivery::macos) struct MarkedWords {
    state: Mutex<State>,
    kept: Condvar,
    /// The words were still marked when a thread kept them, so the app has them.
    was_marked: AtomicBool,
}

#[derive(Default)]
enum State {
    #[default]
    Off,
    /// The composition is empty until its first words are sent.
    On(Composition),
    /// Keys posted now could still replace the words.
    Keeping,
    /// The words may still be marked, so typing must not go on. A late answer
    /// can still settle them.
    Unsettled(Option<Answer>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::delivery::macos) enum Composed {
    Shown,
    /// None of the words reached the app.
    Not,
    /// Some or all of the words may have reached the app.
    Unconfirmed,
}

impl MarkedWords {
    pub(super) fn start(&self, composition: Composition) {
        *self.state() = State::On(composition);
    }

    pub(in crate::delivery::macos) fn is_on(&self) -> bool {
        matches!(*self.state(), State::On(_))
    }

    pub(in crate::delivery::macos) fn has_words(&self) -> bool {
        matches!(&*self.state(), State::On(composition) if !composition.is_empty())
    }

    /// Whether offering words could take time. The app in front may be another
    /// one by then.
    pub(in crate::delivery::macos) fn may_wait(&self) -> bool {
        !matches!(*self.state(), State::Off)
    }

    /// `on_failure` runs before the earlier words are kept.
    pub(super) fn add(&self, text: &str, on_failure: impl FnOnce(&'static str)) -> Composed {
        if !Composition::takes(text) {
            self.keep();
        }
        self.settle();
        let answer = {
            let mut state = self.state();
            let composition = match &mut *state {
                State::On(composition) => composition,
                State::Off => return Composed::Not,
                State::Keeping | State::Unsettled(_) => return Composed::Unconfirmed,
            };
            let is_first = composition.is_empty();
            let answer = composition.append(text);
            if answer.is_none() && is_first {
                // Nothing was ever marked, so keys can type the words.
                *state = State::Off;
            }
            answer
        };
        let mut outcome = answer.as_ref().map(|answer| answer.wait(ANSWER_BUDGET));
        on_failure(match outcome {
            Some(CompositionOutcome::Applied) => return Composed::Shown,
            Some(CompositionOutcome::Refused) => "the marked text changed",
            Some(CompositionOutcome::Unconfirmed) => "the marked text was not confirmed",
            None => "the input method left",
        });
        self.keep();
        self.settle();
        if self.may_wait() {
            return Composed::Unconfirmed;
        }
        if outcome == Some(CompositionOutcome::Unconfirmed) {
            // The input method answers in order, so by now it has also answered
            // a command it was slow to run.
            outcome = answer.map(|answer| answer.wait(Duration::ZERO));
        }
        match outcome {
            Some(CompositionOutcome::Refused) | None => Composed::Not,
            Some(CompositionOutcome::Applied) => Composed::Shown,
            Some(CompositionOutcome::Unconfirmed) if self.was_marked.load(Ordering::Acquire) => {
                Composed::Shown
            }
            Some(CompositionOutcome::Unconfirmed) => Composed::Unconfirmed,
        }
    }

    /// Returns once no thread is keeping the words. True when this call kept
    /// them and they were still marked, so the caret is right after them.
    pub(in crate::delivery::macos) fn keep(&self) -> bool {
        let composition = {
            let mut state = self.state();
            match std::mem::take(&mut *state) {
                State::On(composition) if composition.is_empty() => return false,
                State::On(composition) => {
                    *state = State::Keeping;
                    composition
                }
                other => {
                    *state = other;
                    drop(state);
                    self.await_keep();
                    return false;
                }
            }
        };
        let answer = composition.end(CompositionEnd::Keep);
        let outcome = answer.as_ref().map(|answer| answer.wait(ANSWER_BUDGET));
        let was_marked = outcome == Some(CompositionOutcome::Applied);
        if was_marked {
            self.was_marked.store(true, Ordering::Release);
        }
        *self.state() = match outcome {
            Some(CompositionOutcome::Applied | CompositionOutcome::Refused) => State::Off,
            Some(CompositionOutcome::Unconfirmed) | None => State::Unsettled(answer),
        };
        self.kept.notify_all();
        was_marked
    }

    /// Waits for another thread that is keeping the words, for no longer than
    /// a held key can.
    pub(super) fn await_keep(&self) {
        drop(self.after_keep(ANSWER_BUDGET));
    }

    pub(in crate::delivery::macos) fn settle(&self) {
        let answer = match &mut *self.after_keep(KEEP_BUDGET) {
            State::Unsettled(answer) => answer.take(),
            _ => None,
        };
        let outcome = answer.map(|answer| answer.wait(STALL_BUDGET));
        if outcome == Some(CompositionOutcome::Applied) {
            self.was_marked.store(true, Ordering::Release);
        }
        if matches!(
            outcome,
            Some(CompositionOutcome::Applied | CompositionOutcome::Refused)
        ) {
            *self.state() = State::Off;
        }
    }

    /// `None` when there are no words to remove, or `may_remove` says no.
    pub(super) fn remove(&self, may_remove: impl FnOnce() -> bool) -> Option<UndoOutcome> {
        let composition = {
            let mut state = self.state();
            match std::mem::replace(&mut *state, State::Unsettled(None)) {
                State::On(composition) if !composition.is_empty() && may_remove() => composition,
                other => {
                    *state = other;
                    return None;
                }
            }
        };
        let answer = composition.end(CompositionEnd::Remove);
        let outcome = answer.map(|answer| answer.wait(ANSWER_BUDGET));
        *self.state() = State::Off;
        Some(match outcome {
            Some(CompositionOutcome::Applied) => UndoOutcome::Removed,
            Some(CompositionOutcome::Refused) => UndoOutcome::Refused,
            Some(CompositionOutcome::Unconfirmed) | None => UndoOutcome::Unconfirmed,
        })
    }

    #[cfg(feature = "test-util")]
    pub(super) fn mark_test_words(&self, input_method: &super::super::InputMethod) {
        let mut composition = input_method.compose_in(1).expect("held keys");
        composition
            .append("words")
            .expect("an attached input method");
        self.start(composition);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn after_keep(&self, limit: Duration) -> MutexGuard<'_, State> {
        self.kept
            .wait_timeout_while(self.state(), limit, |state| matches!(state, State::Keeping))
            .unwrap_or_else(|error| error.into_inner())
            .0
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread;

    use super::*;
    use crate::delivery::macos::input_method::CompositionAction;
    use crate::delivery::macos::input_method::testing::attached;
    use crate::delivery::macos::undo::DictationUndo;

    fn composing(
        answer: impl FnMut(&CompositionAction) -> CompositionOutcome + Send + 'static,
    ) -> (DictationUndo, Arc<Mutex<Vec<CompositionAction>>>) {
        let (input_method, asked) = attached(answer);
        let undo = DictationUndo::default();
        undo.compose_with(input_method.compose_in(1).unwrap());
        (undo, asked)
    }

    fn ends(asked: &Mutex<Vec<CompositionAction>>) -> Vec<CompositionEnd> {
        let asked = asked.lock().unwrap();
        asked
            .iter()
            .filter_map(|action| match action {
                CompositionAction::End { end, .. } => Some(*end),
                CompositionAction::Compose { .. } => None,
            })
            .collect()
    }

    #[test]
    fn undo_removes_composed_words_once() {
        let (undo, asked) = composing(|_| CompositionOutcome::Applied);
        assert_eq!(undo.compose("hello"), Composed::Shown);
        assert_eq!(undo.compose(" there"), Composed::Shown);

        assert_eq!(undo.undo(), UndoOutcome::Removed);
        undo.discard();
        assert_eq!(undo.undo(), UndoOutcome::Refused);

        assert_eq!(ends(&asked), [CompositionEnd::Remove]);
        let texts: Vec<_> = asked
            .lock()
            .unwrap()
            .iter()
            .filter_map(|action| match action {
                CompositionAction::Compose { text, .. } => Some(text.clone()),
                CompositionAction::End { .. } => None,
            })
            .collect();
        assert_eq!(texts, ["hello", "hello there"]);
    }

    #[test]
    fn a_key_a_return_and_a_finish_each_keep_the_words_before_returning() {
        let stops: [fn(&DictationUndo); 3] = [
            |undo| assert!(undo.before_passing()),
            |undo| assert!(undo.reserve_return().is_some()),
            DictationUndo::discard,
        ];
        for stop in stops {
            let (undo, asked) = composing(|_| CompositionOutcome::Applied);
            assert_eq!(undo.compose("hello"), Composed::Shown);

            stop(&undo);

            assert_eq!(ends(&asked), [CompositionEnd::Keep]);
            assert_eq!(undo.compose(" there"), Composed::Not);
            assert_eq!(undo.undo(), UndoOutcome::Refused);
        }
    }

    #[test]
    fn the_next_word_waits_until_a_key_has_kept_the_earlier_ones() {
        let (reached, keeping) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (undo, _asked) = composing(move |action| {
            if matches!(action, CompositionAction::End { .. }) {
                reached.send(()).unwrap();
                released.recv().unwrap();
            }
            CompositionOutcome::Applied
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);

        thread::scope(|scope| {
            scope.spawn(|| undo.before_passing());
            keeping.recv().unwrap();
            let next = scope.spawn(|| undo.compose(" there"));
            thread::sleep(Duration::from_millis(50));
            assert!(!next.is_finished(), "a word went out over marked text");
            release.send(()).unwrap();
            assert_eq!(next.join().unwrap(), Composed::Not);
        });
    }

    #[test]
    fn a_key_waits_while_another_thread_keeps_the_words() {
        let (reached, keeping) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (undo, _asked) = composing(move |action| {
            if matches!(action, CompositionAction::End { .. }) {
                reached.send(()).unwrap();
                released.recv().unwrap();
            }
            CompositionOutcome::Applied
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);

        thread::scope(|scope| {
            scope.spawn(|| undo.discard());
            keeping.recv().unwrap();
            let key = scope.spawn(|| undo.before_passing());
            thread::sleep(Duration::from_millis(50));
            assert!(!key.is_finished(), "a key passed over marked text");
            release.send(()).unwrap();
            key.join().unwrap();
        });
        assert_eq!(undo.reserve_return(), Some(false));
    }

    #[test]
    fn a_stalled_editor_delays_typing_but_does_not_end_it() {
        let (undo, _asked) = composing(|action| {
            if matches!(action, CompositionAction::End { .. }) {
                thread::sleep(ANSWER_BUDGET + Duration::from_millis(100));
            }
            CompositionOutcome::Applied
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);
        thread::scope(|scope| {
            scope.spawn(|| undo.before_passing());
            while undo.marked().has_words() {
                thread::yield_now();
            }
            assert_eq!(undo.compose(" there"), Composed::Not);
        });
    }

    #[test]
    fn a_key_that_keeps_slowly_shown_words_does_not_end_the_dictation() {
        let (reached, composing_second) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let (undo, _asked) = composing(move |action| match action {
            CompositionAction::Compose { text, .. } if text != "hello" => {
                reached.send(()).unwrap();
                released.recv().unwrap();
                CompositionOutcome::Unconfirmed
            }
            _ => CompositionOutcome::Applied,
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);

        thread::scope(|scope| {
            let word = scope.spawn(|| undo.compose(" there"));
            composing_second.recv().unwrap();
            scope.spawn(|| undo.before_passing());
            while undo.marked().has_words() {
                thread::yield_now();
            }
            release.send(()).unwrap();
            assert_eq!(word.join().unwrap(), Composed::Shown);
        });
    }

    #[test]
    fn a_late_refusal_sends_the_words_as_keys() {
        let mut is_first = true;
        let (undo, _asked) = composing(move |_| {
            if std::mem::take(&mut is_first) {
                return CompositionOutcome::Applied;
            }
            thread::sleep(ANSWER_BUDGET + Duration::from_millis(50));
            CompositionOutcome::Refused
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);
        assert_eq!(undo.compose(" there"), Composed::Not);
    }

    #[test]
    fn words_go_out_as_keys_once_the_input_method_left_before_the_first() {
        let input_method = crate::delivery::macos::InputMethod::default();
        let attachment = input_method.attach();
        attachment.set_holds_keys(true);
        let undo = DictationUndo::default();
        undo.compose_with(input_method.compose_in(1).unwrap());
        drop(attachment);

        assert_eq!(undo.compose("hello"), Composed::Not);
        assert_eq!(undo.compose(" there"), Composed::Not);
        assert!(undo.is_discarded());
    }

    #[test]
    fn nothing_types_over_words_that_may_still_be_marked() {
        let (undo, _asked) = composing(|action| match action {
            CompositionAction::Compose { .. } => CompositionOutcome::Applied,
            CompositionAction::End { .. } => CompositionOutcome::Unconfirmed,
        });
        assert_eq!(undo.compose("hello"), Composed::Shown);
        assert!(undo.before_passing());

        assert_eq!(undo.compose(" there"), Composed::Unconfirmed);
        assert!(undo.reserve_return().is_none());
    }

    #[test]
    fn a_key_before_the_first_word_leaves_undo_on() {
        let (undo, _asked) = composing(|_| CompositionOutcome::Applied);
        assert!(!undo.before_passing());
        assert_eq!(undo.compose("hello"), Composed::Shown);
        assert_eq!(undo.undo(), UndoOutcome::Removed);
    }

    #[test]
    fn a_line_break_keeps_the_words_and_goes_out_as_keys() {
        let (undo, asked) = composing(|_| CompositionOutcome::Applied);
        assert_eq!(undo.compose("hello"), Composed::Shown);
        assert_eq!(undo.compose("\nthere"), Composed::Not);
        assert_eq!(ends(&asked), [CompositionEnd::Keep]);
    }

    #[test]
    fn refused_words_may_be_typed_and_unconfirmed_ones_may_not() {
        let (refused, _asked) = composing(|action| match action {
            CompositionAction::Compose { .. } => CompositionOutcome::Refused,
            CompositionAction::End { .. } => CompositionOutcome::Applied,
        });
        assert_eq!(refused.compose("hello"), Composed::Not);
        assert!(refused.is_discarded());

        let (lost, _asked) = composing(|_| CompositionOutcome::Unconfirmed);
        assert_eq!(lost.compose("hello"), Composed::Unconfirmed);
        assert!(lost.is_discarded());

        let (late, _asked) = composing(|action| match action {
            CompositionAction::Compose { .. } => CompositionOutcome::Unconfirmed,
            CompositionAction::End { .. } => CompositionOutcome::Applied,
        });
        assert_eq!(late.compose("hello"), Composed::Shown);
        assert!(late.is_discarded());
    }

    #[test]
    fn a_removal_the_field_did_not_show_is_not_reported_as_done() {
        for (answer, outcome) in [
            (CompositionOutcome::Refused, UndoOutcome::Refused),
            (CompositionOutcome::Unconfirmed, UndoOutcome::Unconfirmed),
        ] {
            let (undo, _asked) = composing(move |action| match action {
                CompositionAction::Compose { .. } => CompositionOutcome::Applied,
                CompositionAction::End { .. } => answer,
            });
            assert_eq!(undo.compose("hello"), Composed::Shown);
            assert_eq!(undo.undo(), outcome);
        }
    }

    #[test]
    fn a_terminal_takes_keys_instead_of_marked_text() {
        let (undo, _asked) = composing(|_| CompositionOutcome::Applied);
        assert!(undo.marked().is_on());
        undo.marked().keep();
        assert!(!undo.marked().is_on());
        assert_eq!(undo.compose("ls"), Composed::Not);
    }
}
