//! Aria's input method shows dictated words as marked text, which the app
//! itself tracks as unfinished. Removing them needs no search for where they
//! are, so it works in editors that hide their text from Accessibility.
//!
//! A key that reaches the app during marked text replaces it. So nothing is
//! marked unless the hotkey's tap can hold keys until the words are kept.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::mpsc;

/// Longer than the input method waits for the app, twice, since a command can
/// queue behind another. A held key waits this long at most, which stays under
/// the second macOS gives a tap before disabling it.
pub(super) const ANSWER_BUDGET: Duration = Duration::from_millis(600);

#[derive(Clone, Default)]
pub struct InputMethod(Arc<Shared>);

#[derive(Default)]
struct Shared {
    ids: AtomicU64,
    attached: Mutex<Option<Attached>>,
}

struct Attached {
    id: u64,
    holds_keys: bool,
    commands: mpsc::UnboundedSender<InputMethodCommand>,
    waiting: Vec<(u64, SyncSender<CompositionOutcome>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputMethodCommand {
    pub id: u64,
    pub action: CompositionAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompositionAction {
    /// `text` is everything composed so far.
    Compose {
        composition: u64,
        process: u32,
        text: String,
    },
    End {
        composition: u64,
        end: CompositionEnd,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositionEnd {
    Keep,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositionOutcome {
    Applied,
    /// The command was not carried out. Words already in the field stay, and
    /// may no longer be marked.
    Refused,
    Unconfirmed,
}

/// Holds the input method's place until dropped.
pub struct InputMethodAttachment {
    input_method: InputMethod,
    id: u64,
    commands: mpsc::UnboundedReceiver<InputMethodCommand>,
}

impl InputMethod {
    /// Replaces an earlier attachment, whose `next` then returns `None`.
    pub fn attach(&self) -> InputMethodAttachment {
        let id = self.next_id();
        let (sender, commands) = mpsc::unbounded_channel();
        *self.attached() = Some(Attached {
            id,
            holds_keys: false,
            commands: sender,
            waiting: Vec::new(),
        });
        InputMethodAttachment {
            input_method: self.clone(),
            id,
            commands,
        }
    }

    pub(super) fn compose_in(&self, process: u32) -> Option<Composition> {
        let attachment = self
            .attached()
            .as_ref()
            .filter(|attached| attached.holds_keys)?
            .id;
        Some(Composition {
            input_method: self.clone(),
            attachment,
            id: self.next_id(),
            process,
            text: String::new(),
        })
    }

    /// `None` when the input method has left, so it can't have run the command.
    fn send(&self, attachment: u64, action: CompositionAction) -> Option<Answer> {
        let id = self.next_id();
        let (answer, answered) = sync_channel(1);
        let mut attached = self.attached();
        let attached = attached
            .as_mut()
            .filter(|attached| attached.id == attachment)?;
        attached
            .commands
            .send(InputMethodCommand { id, action })
            .ok()?;
        attached.waiting.push((id, answer));
        Some(Answer(answered))
    }

    fn next_id(&self) -> u64 {
        self.0.ids.fetch_add(1, Ordering::Relaxed)
    }

    fn attached(&self) -> MutexGuard<'_, Option<Attached>> {
        self.0
            .attached
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl InputMethodAttachment {
    pub async fn next(&mut self) -> Option<InputMethodCommand> {
        self.commands.recv().await
    }

    pub fn set_holds_keys(&self, holds_keys: bool) {
        self.with(|attached| attached.holds_keys = holds_keys);
    }

    pub fn answer(&self, command: u64, outcome: CompositionOutcome) {
        self.with(|attached| {
            if let Some(index) = attached.waiting.iter().position(|(id, _)| *id == command) {
                let (_, waiting) = attached.waiting.swap_remove(index);
                // A delivery that stopped waiting has nobody left to tell.
                let _ = waiting.send(outcome);
            }
        });
    }

    fn with(&self, change: impl FnOnce(&mut Attached)) {
        if let Some(attached) = self
            .input_method
            .attached()
            .as_mut()
            .filter(|attached| attached.id == self.id)
        {
            change(attached);
        }
    }
}

impl Drop for InputMethodAttachment {
    fn drop(&mut self) {
        let mut attached = self.input_method.attached();
        if attached.as_ref().is_some_and(|now| now.id == self.id) {
            *attached = None;
        }
    }
}

/// Wait on it without holding `Shared::attached`, which an answer needs.
pub(super) struct Answer(Receiver<CompositionOutcome>);

impl Answer {
    /// An input method that left may have run the command first.
    pub(super) fn wait(&self, limit: Duration) -> CompositionOutcome {
        self.0
            .recv_timeout(limit)
            .unwrap_or(CompositionOutcome::Unconfirmed)
    }
}

pub(super) struct Composition {
    input_method: InputMethod,
    attachment: u64,
    id: u64,
    process: u32,
    text: String,
}

impl Composition {
    /// Editors handle a line break inside marked text unreliably.
    pub(super) fn takes(text: &str) -> bool {
        !text.chars().any(char::is_control) && !super::super::holds_line_break(text)
    }

    pub(super) fn append(&mut self, text: &str) -> Option<Answer> {
        self.text.push_str(text);
        self.input_method.send(
            self.attachment,
            CompositionAction::Compose {
                composition: self.id,
                process: self.process,
                text: self.text.clone(),
            },
        )
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(super) fn end(self, end: CompositionEnd) -> Option<Answer> {
        self.input_method.send(
            self.attachment,
            CompositionAction::End {
                composition: self.id,
                end,
            },
        )
    }
}

#[cfg(test)]
pub(super) mod testing {
    use super::*;

    pub(in crate::delivery::macos) fn attached(
        mut answer: impl FnMut(&CompositionAction) -> CompositionOutcome + Send + 'static,
    ) -> (InputMethod, Arc<Mutex<Vec<CompositionAction>>>) {
        let input_method = InputMethod::default();
        let mut attachment = input_method.attach();
        attachment.set_holds_keys(true);
        let asked = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&asked);
        std::thread::spawn(move || {
            while let Some(command) = attachment.commands.blocking_recv() {
                let outcome = answer(&command.action);
                record.lock().unwrap().push(command.action);
                attachment.answer(command.id, outcome);
            }
        });
        (input_method, asked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_composes_while_keys_cannot_be_held() {
        let input_method = InputMethod::default();
        assert!(input_method.compose_in(1).is_none());

        let attachment = input_method.attach();
        assert!(input_method.compose_in(1).is_none());

        attachment.set_holds_keys(true);
        assert!(input_method.compose_in(1).is_some());

        drop(attachment);
        assert!(input_method.compose_in(1).is_none());
    }

    #[test]
    fn a_replaced_input_method_neither_answers_nor_detaches_the_new_one() {
        let input_method = InputMethod::default();
        let mut first = input_method.attach();
        let second = input_method.attach();
        second.set_holds_keys(true);

        assert_eq!(first.commands.blocking_recv(), None);
        first.set_holds_keys(false);
        drop(first);

        assert!(input_method.compose_in(1).is_some());
    }

    #[test]
    fn a_command_to_an_input_method_that_left_stays_unconfirmed() {
        let input_method = InputMethod::default();
        let attachment = input_method.attach();
        attachment.set_holds_keys(true);
        let mut composition = input_method.compose_in(1).unwrap();
        let answer = composition.append("words").unwrap();
        drop(attachment);

        assert_eq!(answer.wait(ANSWER_BUDGET), CompositionOutcome::Unconfirmed);
        let _replacement = input_method.attach();
        assert!(composition.end(CompositionEnd::Keep).is_none());
    }

    #[test]
    fn line_breaks_and_control_characters_are_never_marked() {
        assert!(Composition::takes("héllo 𝄞 there "));
        for text in ["a\nb", "a\tb", "a\u{2028}b"] {
            assert!(!Composition::takes(text), "{text:?}");
        }
    }
}
