use std::fmt;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax, cf};
use objc2::rc::autoreleasepool;

use super::input_method::Composition;
use super::{caret, element, insertable, observe, placement};
use crate::delivery::{MAX_TEXT_BYTES, UndoOutcome};

mod cursor;
mod deselect;
mod marked;
mod screen;
mod terminal;
mod tmux;
mod watch;
use cursor::CursorInsertion;
pub use deselect::Deselect;
use deselect::LeftSelection;
pub(super) use marked::{Composed, MarkedWords};
pub(super) use screen::Backspace;
use screen::ScreenInsertion;
use terminal::Terminal;
use tmux::TmuxInsertion;
use watch::Watch;

const EDIT_BUDGET: Duration = Duration::from_millis(100);
// VS Code can take 10–21 ms per selection check.
const VERIFY_BUDGET: Duration = Duration::from_millis(300);
// A posted key can't be taken back, and a busy editor can apply it late.
const KEY_BUDGET: Duration = Duration::from_secs(1);
// VS Code ignores a selection set within this long of its own redraw, yet
// Accessibility reports it as set.
const SELECTION_IGNORED: Duration = Duration::from_millis(100);
const SETTLE: Duration = SELECTION_IGNORED.saturating_add(Duration::from_millis(30));
const RESTORE_BUDGET: Duration = Duration::from_millis(300);
const ATTEMPTS: usize = 3;
const SELECTION_WAIT_SLICE: Duration = Duration::from_millis(10);

fn in_front(process: u32) -> bool {
    super::frontmost_process().ok() == Some(process) && !super::secure_input_enabled()
}

fn field_focus(
    application: &ax::UiElement,
    field: &ax::UiElement,
    process: u32,
    until: Instant,
) -> Option<bool> {
    let current = element::focused_element(application, until);
    if super::frontmost_process().ok()? != process {
        return Some(false);
    }
    if super::secure_input_enabled() {
        return None;
    }
    Some(current.ok()?.equal(field))
}

#[derive(Clone, Default)]
pub struct DictationUndo(Arc<UndoState>);

impl fmt::Debug for DictationUndo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DictationUndo").finish_non_exhaustive()
    }
}

#[derive(Default)]
struct UndoState {
    cancel: CancelToken,
    refusal: OnceLock<&'static str>,
    candidate: Mutex<Candidate>,
    marked: MarkedWords,
    selection_changed: Condvar,
    left_selection: Mutex<Option<LeftSelection>>,
}

enum Ineligible {
    Field(&'static str),
    FocusMoved(&'static str),
}

#[derive(Default)]
enum Candidate {
    #[default]
    Empty,
    Watching(Watch),
    CapturingTerminal,
    Tracking(Insertion),
    TrackingTerminal(Terminal),
    #[cfg(feature = "test-util")]
    TestField(Arc<Mutex<String>>, String),
    Verifying {
        field: Option<arc::R<ax::UiElement>>,
    },
    Removing {
        field: Option<arc::R<ax::UiElement>>,
        notified: bool,
    },
    Discarded,
}

struct Insertion {
    _watch: Watch,
    process: u32,
    field: arc::R<ax::UiElement>,
    deletion: Deletion,
    range: cf::Range,
    text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deletion {
    SelectedText,
    // Web editors can acknowledge a selected-text write and ignore it.
    Backspace,
}

impl Deletion {
    fn check_field(self, field: &ax::UiElement, until: Instant) -> Result<(), &'static str> {
        let writable = element::is_selection_settable(field, until)?
            && (self == Self::Backspace || element::is_selected_text_settable(field, until)?);
        writable.then_some(()).ok_or("selection not writable")
    }

    fn confirm_budget(self) -> Duration {
        match self {
            Self::SelectedText => EDIT_BUDGET,
            Self::Backspace => KEY_BUDGET,
        }
    }
}

impl DictationUndo {
    pub(super) fn prepare(&self, process: u32) {
        if !self.is_discarded() {
            Watch::start(process, self);
        }
    }

    /// Starts the watch only if the app's terminal has focus. Marked text needs
    /// no watch, and a watch that fails to start would discard its undo.
    pub(super) fn prepare_web_terminal(&self, process: u32) {
        let undo = self.clone();
        let spawned = thread::Builder::new()
            .name("aria-undo-terminal".into())
            .spawn(move || {
                let deadline = Instant::now() + watch::START_BUDGET;
                autoreleasepool(|_| {
                    // The app may still be building its accessibility tree.
                    while !undo.is_discarded() && Instant::now() < deadline {
                        match caret::read_focus(process, deadline) {
                            Ok(focus) if focus.shown == caret::ShownCaret::Element => {
                                return undo.prepare(process);
                            }
                            Ok(_) => return,
                            Err(_) => thread::sleep(SELECTION_WAIT_SLICE),
                        }
                    }
                });
            });
        if let Err(error) = spawned {
            tracing::debug!(%error, "no undo in the app's terminal");
        }
    }

    pub(super) fn compose_with(&self, composition: Composition) {
        self.0.marked.start(composition);
        // A discard that came first found nothing to end.
        if self.is_discarded() {
            self.0.marked.keep();
        }
    }

    pub(super) fn marked(&self) -> &MarkedWords {
        &self.0.marked
    }

    pub(super) fn compose(&self, text: &str) -> Composed {
        let mut has_failed = false;
        let composed = self.0.marked.add(text, |reason| {
            has_failed = true;
            self.refused(reason);
            self.0.cancel.cancel();
        });
        if has_failed {
            self.discard();
        }
        composed
    }

    /// Runs before a key reaches the app, and as a click does. Keeps composed
    /// words, which a key would replace, and gives up on a terminal whose caret
    /// can move without a trace. True when that ended the undo.
    pub fn before_passing(&self) -> bool {
        let ends = self.0.marked.has_words()
            || self.update(|candidate| match candidate {
                Candidate::CapturingTerminal => true,
                Candidate::TrackingTerminal(terminal) => !terminal.reports_caret(),
                _ => false,
            });
        if ends {
            self.discard_for("a key or click during dictation");
        } else {
            self.0.marked.await_keep();
        }
        ends
    }

    fn watching(&self, watch: Watch) -> bool {
        self.update(|candidate| {
            if !matches!(candidate, Candidate::Empty) || self.is_discarded() {
                return false;
            }
            *candidate = Candidate::Watching(watch);
            true
        })
    }

    fn update<T>(&self, f: impl FnOnce(&mut Candidate) -> T) -> T {
        let mut candidate = self.0.candidate.lock().unwrap_or_else(|e| e.into_inner());
        let result = f(&mut candidate);
        drop(candidate);
        // The input tap may have marked this press while we held the lock.
        if self.is_discarded() {
            self.clear();
        }
        result
    }

    /// `None` when a Return must not follow the words. True when the caret is
    /// known to be right after them.
    pub(super) fn reserve_return(&self) -> Option<bool> {
        let follows_words = self.0.marked.keep();
        self.0.marked.settle();
        if self.0.marked.may_wait() {
            return None;
        }
        let reserved = self.update(|candidate| {
            if matches!(candidate, Candidate::Removing { .. }) {
                return false;
            }
            self.0.cancel.cancel();
            *candidate = Candidate::Discarded;
            self.0.selection_changed.notify_one();
            true
        });
        reserved.then_some(follows_words)
    }

    fn reserve_edit(&self) -> bool {
        self.update(|candidate| {
            if self.is_discarded() {
                return false;
            }
            let field = match candidate {
                Candidate::Verifying { field } | Candidate::Removing { field, .. } => {
                    field.as_ref().map(|tracked| tracked.retained())
                }
                _ => return false,
            };
            // A focus change must not give the phone its Return offer back.
            *candidate = Candidate::Removing {
                field,
                notified: false,
            };
            true
        })
    }

    fn selection_changed(&self) {
        self.update(|candidate| {
            if let Candidate::Removing { notified, .. } = candidate {
                *notified = true;
                self.0.selection_changed.notify_one();
            }
        });
    }

    fn focus_changed(&self, element: &ax::UiElement) {
        // AX supplies the newly focused element. Reading focus now could see
        // the original field again, losing the intervening switch.
        let allowed = self.update(|candidate| match candidate {
            Candidate::Watching(_) | Candidate::CapturingTerminal => true,
            Candidate::Tracking(insertion) => insertion.field.equal(element),
            Candidate::TrackingTerminal(terminal) => {
                terminal.field().is_some_and(|field| field.equal(element))
            }
            Candidate::Verifying { field } | Candidate::Removing { field, .. } => {
                field.as_ref().is_some_and(|tracked| tracked.equal(element))
            }
            _ => false,
        });
        if !allowed {
            self.discard_for("focus changed during dictation");
        }
    }

    fn deactivated(&self) {
        let allowed = self.update(|candidate| matches!(candidate, Candidate::Watching(_)));
        if !allowed {
            self.discard_for("app deactivated");
        }
    }

    fn cancel(&self) -> &CancelToken {
        &self.0.cancel
    }

    // Editors can capitalize the first word or curl quotes after the caret
    // lands. Only a change observed while typing can update the receipt.
    fn value_changed(&self, field: &ax::UiElement, deadline: Instant) {
        let Some((process, (caret, range, offset))) = self.update(|candidate| match candidate {
            Candidate::Tracking(insertion) if insertion.field.equal(field) => {
                Some((insertion.process, insertion.formatting_range()?))
            }
            _ => None,
        }) else {
            return;
        };
        if self.is_discarded()
            || !in_front(process)
            || element::selection(field, deadline) != Ok(caret)
            || element::limit(field, deadline).is_err()
        {
            return;
        }
        let Some(value) = element::parameterized(
            field,
            ax::param_attr::string_for_range(),
            &ax::Value::with_cf_range(&range),
        ) else {
            return;
        };
        let Some(text) = value.try_as_string().filter(|s| s.len() == range.len) else {
            return;
        };
        self.update(|candidate| {
            if let Candidate::Tracking(insertion) = candidate
                && insertion.caret() == Some(caret)
                && !matches_units(text, range.len, &insertion.text[offset..])
            {
                insertion.observe_formatting(offset, &text.to_string());
            }
        });
    }

    // An app may acknowledge a write before it moves the caret.
    // A different selection belongs to the user, so stop at the first change.
    fn await_selection(
        &self,
        deadline: Instant,
        previous: cf::Range,
        edit: Edit,
        read: impl Fn() -> Option<cf::Range>,
    ) -> Option<cf::Range> {
        // A new press can prevent the next edit, not recall a deletion in flight.
        let waiting = || matches!(edit, Edit::Delete) || !self.is_discarded();
        while waiting() && Instant::now() < deadline {
            let selection = read()?;
            if selection != previous {
                return Some(selection);
            }
            let slice = deadline
                .saturating_duration_since(Instant::now())
                .min(SELECTION_WAIT_SLICE);
            if slice.is_zero() {
                return None;
            }
            let candidate = self.0.candidate.lock().ok()?;
            let (mut candidate, timeout) = self
                .0
                .selection_changed
                .wait_timeout_while(candidate, slice, |state| {
                    matches!(
                        state,
                        Candidate::Removing {
                            notified: false,
                            ..
                        }
                    ) && waiting()
                })
                .ok()?;
            let Candidate::Removing { notified, .. } = &mut *candidate else {
                return None;
            };
            if !std::mem::take(notified) && !timeout.timed_out() {
                return None;
            }
        }
        None
    }

    pub fn discard(&self) {
        self.0.cancel.cancel();
        self.0.marked.keep();
        self.clear();
        self.0.selection_changed.notify_one();
    }

    fn refused(&self, reason: &'static str) -> bool {
        let _ = self.0.refusal.set(reason);
        false
    }

    pub(super) fn discard_for(&self, reason: &'static str) {
        self.refused(reason);
        self.discard();
    }

    fn is_interrupted(&self, in_front: impl Fn() -> bool) -> bool {
        self.is_discarded() || !in_front()
    }

    /// The person may act while this waits for the lock.
    fn reserve_edit_while(&self, in_front: impl Fn() -> bool) -> bool {
        !self.is_interrupted(&in_front) && self.reserve_edit() && !self.is_interrupted(&in_front)
    }

    fn clear(&self) {
        if let Ok(mut candidate) = self.0.candidate.try_lock()
            && !matches!(*candidate, Candidate::Removing { .. })
        {
            *candidate = Candidate::Discarded;
        }
    }

    pub(super) fn is_discarded(&self) -> bool {
        self.0.cancel.is_cancelled()
    }

    pub(super) fn before_post(
        &self,
        process: u32,
        focus: &mut caret::Focus,
        deadline: Instant,
    ) -> Result<(), caret::Refusal> {
        let until = deadline.min(Instant::now() + EDIT_BUDGET);
        if self.update(|candidate| matches!(candidate, Candidate::Tracking(_))) {
            if let Some(caret) = self.lagging_caret(focus.selection())
                && await_caret(&focus.element, caret, until)
            {
                focus.shown = caret::ShownCaret::Selection(caret);
            }
            // WebKit can curl quotes without sending a value notification.
            self.value_changed(&focus.element, until);
            focus
                .check_focus(deadline)
                .inspect_err(|error| self.discard_for(error.reason()))?;
        }
        self.before_post_with(process, focus, || {
            let until = deadline.min(Instant::now() + EDIT_BUDGET);
            let web = element::has_ancestor(
                &focus.element,
                &focus.application,
                |role| role == "AXWebArea",
                until,
            )
            .map_err(Ineligible::Field)?;
            let deletion = if web {
                Deletion::Backspace
            } else {
                Deletion::SelectedText
            };
            deletion
                .check_field(&focus.element, until)
                .map_err(Ineligible::Field)?;
            if element::selection(&focus.element, deadline).ok() != focus.selection() {
                return Err(Ineligible::FocusMoved("selection changed during the read"));
            }
            focus
                .check_focus(deadline)
                .map_err(|refusal| Ineligible::FocusMoved(refusal.reason()))?;
            Ok(deletion)
        })
        .map_err(caret::Refusal::Unreadable)
    }

    // Safari can show the new text before moving the caret.
    fn lagging_caret(&self, selection: Option<cf::Range>) -> Option<cf::Range> {
        let shown = selection.filter(|selection| selection.len == 0)?;
        self.update(|candidate| match candidate {
            Candidate::Tracking(insertion) => insertion
                .caret()
                .filter(|caret| (insertion.range.loc..caret.loc).contains(&shown.loc)),
            _ => None,
        })
    }

    fn before_post_with(
        &self,
        process: u32,
        focus: &caret::Focus,
        choose_deletion: impl FnOnce() -> Result<Deletion, Ineligible>,
    ) -> Result<(), &'static str> {
        if self.is_discarded() {
            return Ok(());
        }
        let Some(selection) = focus.selection().filter(|selection| selection.len == 0) else {
            self.discard_for(if focus.selection().is_some() {
                "selection not empty before post"
            } else {
                "caret unreadable before post"
            });
            return Ok(());
        };
        // Don't hold the observer's lock while waiting for the application.
        let deletion = if self.update(|candidate| matches!(candidate, Candidate::Tracking(_))) {
            None
        } else {
            match choose_deletion() {
                Ok(deletion) => Some(deletion),
                Err(Ineligible::Field(reason)) => {
                    self.discard_for(reason);
                    return Ok(());
                }
                Err(Ineligible::FocusMoved(reason)) => {
                    self.discard_for(reason);
                    return Err(reason);
                }
            }
        };
        self.update(|candidate| {
            match (std::mem::replace(candidate, Candidate::Discarded), deletion) {
                (Candidate::Watching(watch), Some(deletion)) => {
                    *candidate = Candidate::Tracking(Insertion {
                        _watch: watch,
                        process,
                        field: focus.element.retained(),
                        deletion,
                        range: selection,
                        text: String::new(),
                    });
                }
                (Candidate::Tracking(insertion), _) => {
                    if insertion.process != process || !insertion.field.equal(&focus.element) {
                        self.discard_for("field changed between posts");
                    } else if insertion.caret() != Some(selection) {
                        self.discard_for("caret mismatch between posts");
                    } else {
                        *candidate = Candidate::Tracking(insertion);
                    }
                }
                (removing @ Candidate::Removing { .. }, _) => *candidate = removing,
                // A late observer cannot vouch for the first post.
                _ => self.discard_for("observer not ready at first post"),
            }
        });
        Ok(())
    }

    pub(super) fn before_tmux_post(&self, process: u32, pane: &super::paste::TmuxPane) {
        self.capture_once(|watch| {
            let deadline = Instant::now() + tmux::INITIAL_CAPTURE_BUDGET;
            TmuxInsertion::capture_initial(watch, process, pane, deadline, self.cancel())
                .map(|insertion| Terminal::Tmux(Box::new(insertion)))
        });
    }

    /// xterm.js keeps its input on the cursor, so the element's frame shows
    /// where typing goes.
    pub(super) fn before_cursor_post(&self, process: u32, focus: &caret::Focus, deadline: Instant) {
        if self.is_discarded() {
            return;
        }
        let Some(cursor) = placement::element_caret(&focus.element, deadline) else {
            return self.discard_for("terminal cursor unreadable");
        };
        let is_tracked = self.update(|candidate| match candidate {
            Candidate::TrackingTerminal(terminal) => {
                terminal.follow(cursor);
                true
            }
            _ => false,
        });
        if !is_tracked {
            self.capture_once(|watch| {
                let insertion = CursorInsertion::new(watch, process, focus, cursor);
                Ok(Terminal::Cursor(insertion))
            });
        }
    }

    pub(super) fn before_screen_post(&self, process: u32, backspace: impl FnOnce() -> Backspace) {
        self.capture_once(|watch| {
            ScreenInsertion::capture(watch, process, backspace()).map(Terminal::Screen)
        });
    }

    /// A capture after the first post would include the dictated words.
    fn capture_once(&self, capture: impl FnOnce(Watch) -> Result<Terminal, &'static str>) {
        if self.is_discarded() {
            return;
        }
        let watch = self.update(|candidate| {
            if self.is_discarded() {
                return None;
            }
            match candidate {
                Candidate::Watching(_) => {
                    let Candidate::Watching(watch) =
                        std::mem::replace(candidate, Candidate::CapturingTerminal)
                    else {
                        unreachable!()
                    };
                    Some(watch)
                }
                Candidate::TrackingTerminal(_) | Candidate::Removing { .. } => None,
                _ => {
                    self.discard_for("observer not ready at first post");
                    None
                }
            }
        });
        let Some(watch) = watch else {
            return;
        };
        match capture(watch) {
            Ok(terminal) => {
                self.update(|candidate| {
                    if !self.is_discarded() && matches!(candidate, Candidate::CapturingTerminal) {
                        *candidate = Candidate::TrackingTerminal(terminal);
                    }
                });
            }
            Err(reason) => self.discard_for(reason),
        }
    }

    pub(super) fn posted(&self, text: &str) {
        if self.is_discarded() {
            return;
        }
        self.update(|candidate| match candidate {
            Candidate::Tracking(insertion) => {
                if insertion.append(text).is_none() {
                    self.discard_for("insertion too large");
                }
            }
            Candidate::TrackingTerminal(terminal) => {
                if let Err(reason) = terminal.append(text) {
                    self.discard_for(reason);
                }
            }
            _ => self.discard_for("post without tracked range"),
        });
    }

    fn take(&self) -> Option<Candidate> {
        self.update(|candidate| {
            if self.is_discarded() {
                return None;
            }
            let field = match candidate {
                Candidate::Tracking(insertion) if !insertion.text.is_empty() => {
                    Some(insertion.field.retained())
                }
                Candidate::TrackingTerminal(terminal) if terminal.has_text() => {
                    terminal.field().map(ax::UiElement::retained)
                }
                #[cfg(feature = "test-util")]
                Candidate::TestField(..) => None,
                _ => return None,
            };
            Some(std::mem::replace(candidate, Candidate::Verifying { field }))
        })
    }

    pub fn undo(&self) -> UndoOutcome {
        let outcome = match self.0.marked.remove(|| !self.is_discarded()) {
            Some(outcome) => {
                if outcome == UndoOutcome::Refused {
                    self.refused("the marked text changed");
                }
                outcome
            }
            None => self.remove_tracked(),
        };
        let reason = self.0.refusal.get().copied().unwrap_or("edit interrupted");
        match outcome {
            UndoOutcome::Removed => tracing::info!("dictation undo removed text"),
            UndoOutcome::Unconfirmed => {
                tracing::info!(reason, "dictation undo may have removed text");
            }
            UndoOutcome::Refused => tracing::info!(reason, "dictation undo kept text"),
        }
        outcome
    }

    fn remove_tracked(&self) -> UndoOutcome {
        match self.take() {
            Some(Candidate::Tracking(insertion)) => autoreleasepool(|_| insertion.remove(self)),
            Some(Candidate::TrackingTerminal(terminal)) => {
                autoreleasepool(|_| terminal.remove(self))
            }
            #[cfg(feature = "test-util")]
            Some(Candidate::TestField(field, text)) => {
                let mut value = field.lock().unwrap();
                if !value.ends_with(&text) || !self.reserve_edit() {
                    return UndoOutcome::Refused;
                }
                let start = value.len() - text.len();
                value.truncate(start);
                UndoOutcome::Removed
            }
            _ => {
                self.refused("no tracked insertion or interrupted by input");
                UndoOutcome::Refused
            }
        }
    }

    /// `admit` must exclude other deliveries until the caret write finishes.
    pub fn deselect_on_refocus<G>(
        &self,
        worker: &mut Option<Deselect>,
        admit: impl Fn() -> Option<G> + Send + 'static,
    ) {
        if let Some(left) = self.left_selection().take() {
            left.schedule(worker, admit);
        }
    }

    fn left_selection(&self) -> std::sync::MutexGuard<'_, Option<LeftSelection>> {
        self.0
            .left_selection
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    #[cfg(feature = "test-util")]
    pub fn mark_test_words(&self, input_method: &super::InputMethod) {
        self.0.marked.mark_test_words(input_method);
    }

    #[cfg(feature = "test-util")]
    pub fn record_test_insertion(&self, field: Arc<Mutex<String>>, text: &str) {
        *self.0.candidate.lock().unwrap() = Candidate::TestField(field, text.to_owned());
    }
}

const UNITS_PER_READ: cf::Index = 256;

#[derive(Clone, Copy)]
enum Read {
    Focus,
    Selection(cf::Range),
    SettledSelection(cf::Range),
    Text,
}

#[derive(Clone, Copy)]
enum Edit {
    Select(cf::Range),
    Delete,
    Restore(cf::Range),
}

enum EditOutcome {
    Refused,
    Failed,
    /// The deletion went out, so the field may still apply it.
    Unconfirmed,
    /// Backspace removed only the suffix after this caret.
    Shortened(cf::Range),
    Applied,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Removal {
    Removed,
    Refused,
    MaybeSelected,
    Unconfirmed,
    Shortened(cf::Range),
}

impl Insertion {
    fn formatting_range(&self) -> Option<(cf::Range, cf::Range, usize)> {
        let caret = self.caret()?;
        let start = self
            .text
            .ceil_char_boundary(self.text.len().saturating_sub(UNITS_PER_READ as usize));
        let tail = &self.text[start..];
        let offset = if start == 0 && tail.as_bytes().first().is_some_and(u8::is_ascii_lowercase) {
            0
        } else {
            start + tail.find(['\'', '"'])?
        };
        let len = self.text[offset..].encode_utf16().count() as cf::Index;
        Some((
            caret,
            cf::Range {
                loc: caret.loc - len,
                len,
            },
            offset,
        ))
    }

    fn observe_formatting(&mut self, offset: usize, observed: &str) {
        if observed.len() > MAX_TEXT_BYTES - offset {
            return;
        }
        let expected = &self.text[offset..];
        let mut actual = observed.chars();
        for (i, typed) in expected.char_indices() {
            let Some(shown) = actual.next() else { return };
            match (typed, shown) {
                (a, b) if a == b => {}
                (a, b)
                    if offset + i == 0 && a.is_ascii_lowercase() && b == a.to_ascii_uppercase() => {
                }
                ('\'', '‘' | '’') | ('"', '“' | '”') => {}
                _ => return,
            }
        }
        if actual.next().is_none() {
            self.text.replace_range(offset.., observed);
        }
    }

    fn append(&mut self, text: &str) -> Option<()> {
        if text.len() > MAX_TEXT_BYTES - self.text.len() {
            return None;
        }
        let units = cf::Index::try_from(text.encode_utf16().count()).ok()?;
        self.range.len = self.range.len.checked_add(units)?;
        self.caret()?;
        self.text.push_str(text);
        Some(())
    }

    fn caret(&self) -> Option<cf::Range> {
        Some(cf::Range {
            loc: self.range.loc.checked_add(self.range.len)?,
            len: 0,
        })
    }

    fn remove(mut self, undo: &DictationUndo) -> UndoOutcome {
        let mut kept = UndoOutcome::Refused;
        for _ in 0..ATTEMPTS {
            match self.attempt_removal(undo) {
                Removal::Removed => return UndoOutcome::Removed,
                Removal::Refused | Removal::MaybeSelected => return kept,
                Removal::Unconfirmed => return UndoOutcome::Unconfirmed,
                Removal::Shortened(caret) => {
                    kept = UndoOutcome::Unconfirmed;
                    if !self.shorten(caret) {
                        undo.refused("unexpected caret after deletion");
                        return kept;
                    }
                    thread::sleep(SETTLE);
                }
            }
        }
        undo.refused("editor kept ignoring the selection");
        kept
    }

    fn shorten(&mut self, caret: cf::Range) -> bool {
        let kept = caret.loc - self.range.loc;
        let mut units = 0;
        let end = self.text.char_indices().find_map(|(offset, character)| {
            if units == kept {
                return Some(offset);
            }
            units += character.len_utf16() as cf::Index;
            None
        });
        let Some(end) = end else { return false };
        self.text.truncate(end);
        self.range.len = kept;
        true
    }

    fn attempt_removal(&self, undo: &DictationUndo) -> Removal {
        let refused = |reason| {
            undo.refused(reason);
            Removal::Refused
        };
        // Refreshing trust can wait on a helper. Never do it between an AX
        // selection check and the write that depends on it.
        if insertable(observe()).ok() != Some(self.process) {
            return refused("target not available at undo");
        }
        let deadline = Instant::now() + VERIFY_BUDGET;
        let mut focus = match caret::read_focus(self.process, deadline) {
            Ok(focus) => focus,
            Err(error) => return refused(error.reason()),
        };
        let Some(caret) = focus.selection() else {
            return refused("caret unreadable at undo");
        };
        if !focus.element.equal(&self.field) {
            return refused("field changed at undo");
        }
        if Some(caret) != self.caret() {
            return refused("caret mismatch at undo");
        }
        if let Err(reason) = self.deletion.check_field(&self.field, deadline) {
            return refused(reason);
        }
        let focused = |until| field_focus(&focus.application, &self.field, self.process, until);
        let is_focused = |until| focused(until) == Some(true);
        let before = match self.deletion {
            Deletion::Backspace => match element::field_length(&self.field, deadline) {
                Ok(length) if length >= caret.loc as i64 => Some(length),
                _ => return refused("field length unreadable before deletion"),
            },
            Deletion::SelectedText => None,
        };
        let removal = self.remove_with(
            undo,
            deadline,
            Instant::now,
            |read, until| match read {
                Read::Focus => is_focused(until),
                Read::Selection(range) => single_selection(&self.field, range, until) == Some(true),
                Read::SettledSelection(range) => {
                    let ready = self.deletion == Deletion::SelectedText || is_focused(until);
                    thread::sleep(SETTLE);
                    ready && single_selection(&self.field, range, until) == Some(true)
                }
                Read::Text => self.matches(|range, expected| {
                    let unread = |reason| Instant::now() < until && undo.refused(reason);
                    if undo.is_discarded()
                        || !in_front(self.process)
                        || element::limit(&self.field, until).is_err()
                    {
                        return unread("field unavailable during range read");
                    }
                    let value = element::parameterized(
                        &self.field,
                        ax::param_attr::string_for_range(),
                        &ax::Value::with_cf_range(&range),
                    );
                    let Some(text) = value.as_ref().and_then(|value| value.try_as_string()) else {
                        return unread("range unreadable");
                    };
                    matches_units(text, range.len, expected)
                }),
            },
            |edit, until| {
                if element::limit(&focus.element, until).is_err()
                    || (!matches!(edit, Edit::Restore(_))
                        && (!in_front(self.process) || undo.is_discarded()))
                    || Instant::now() >= until
                {
                    return EditOutcome::Refused;
                }
                let sent = match (edit, self.deletion) {
                    // Setting a selection can pull focus back to a web field
                    // the person has left.
                    (Edit::Restore(_), Deletion::Backspace) if !is_focused(until) => false,
                    (Edit::Select(range) | Edit::Restore(range), _) => focus
                        .element
                        .set_attr(
                            ax::attr::selected_text_range(),
                            &ax::Value::with_cf_range(&range),
                        )
                        .is_ok(),
                    (Edit::Delete, Deletion::SelectedText) => match focus
                        .element
                        .set_attr(ax::attr::selected_text(), cf::str!(c""))
                    {
                        Ok(()) => true,
                        Err(ax::err::CANNOT_COMPLETE | ax::err::FAILURE) => {
                            undo.refused("no acknowledgement of deletion");
                            return EditOutcome::Unconfirmed;
                        }
                        Err(_) => false,
                    },
                    // The key goes to whatever has focus, so check that last.
                    (Edit::Delete, Deletion::Backspace) => {
                        is_focused(until)
                            && !undo.is_discarded()
                            && super::post_key(super::DELETE_VIRTUAL_KEY).is_ok()
                    }
                };
                if !sent {
                    undo.refused(match edit {
                        Edit::Select(_) => "selection write failed",
                        Edit::Delete => "deletion not sent",
                        Edit::Restore(_) => "caret restoration failed",
                    });
                    return EditOutcome::Failed;
                }
                let (previous, expected) = match edit {
                    Edit::Select(range) => (caret, range),
                    Edit::Delete => (
                        self.range,
                        cf::Range {
                            loc: self.range.loc,
                            len: 0,
                        },
                    ),
                    Edit::Restore(_) => return EditOutcome::Applied,
                };
                let selection = undo.await_selection(until, previous, edit, || {
                    element::selection(&self.field, until).ok()
                });
                if let (Edit::Delete, Some(before)) = (edit, before) {
                    let Some(now) = selection.filter(|&now| {
                        self.deleted_suffix(now, before, remaining_length(&self.field, now, until))
                    }) else {
                        undo.refused("backspace did not confirm the expected length change");
                        return EditOutcome::Unconfirmed;
                    };
                    if now != expected {
                        return EditOutcome::Shortened(now);
                    }
                }
                if selection == Some(expected) {
                    EditOutcome::Applied
                } else if matches!(edit, Edit::Delete) {
                    undo.refused("deletion not confirmed");
                    EditOutcome::Unconfirmed
                } else {
                    undo.refused("selection not confirmed");
                    EditOutcome::Failed
                }
            },
        );
        if self.deletion == Deletion::Backspace
            && (removal == Removal::MaybeSelected
                || (removal == Removal::Unconfirmed
                    && focused(Instant::now() + EDIT_BUDGET) == Some(false)))
        {
            *undo.left_selection() = Some(LeftSelection::new(self));
        }
        removal
    }

    fn deleted_suffix(&self, now: cf::Range, before: i64, after: Option<i64>) -> bool {
        let end = self.range.loc + self.range.len;
        now.len == 0
            && (self.range.loc..end).contains(&now.loc)
            && after == Some(before - (end - now.loc) as i64)
    }

    fn remove_with(
        &self,
        undo: &DictationUndo,
        deadline: Instant,
        now: impl Fn() -> Instant,
        read: impl Fn(Read, Instant) -> bool,
        mut edit: impl FnMut(Edit, Instant) -> EditOutcome,
    ) -> Removal {
        let Some(caret) = self.caret() else {
            return Removal::Refused;
        };
        let active = || {
            (!undo.is_discarded() || undo.refused("interrupted during verification"))
                && (now() < deadline || undo.refused("verification deadline expired"))
        };
        // A read cut short by the deadline must name the deadline.
        let failed = |reason| active() && undo.refused(reason);
        let current = |range| {
            active()
                && (read(Read::Focus, deadline) || failed("focus lost during verification"))
                && (read(Read::Selection(range), deadline)
                    || failed("selection mismatch during verification"))
                && active()
        };
        let verified = |range| {
            current(range)
                && (read(Read::Text, deadline) || failed("text mismatch"))
                && current(range)
        };
        if !verified(caret) || !undo.reserve_edit() || !current(caret) {
            return Removal::Refused;
        }
        let selected = match edit(Edit::Select(self.range), deadline) {
            EditOutcome::Refused => {
                undo.refused("selection no longer safe");
                return Removal::Refused;
            }
            outcome => matches!(outcome, EditOutcome::Applied),
        };
        let mut outcome = Removal::MaybeSelected;
        if selected && verified(self.range) {
            match edit(Edit::Delete, now() + self.deletion.confirm_budget()) {
                EditOutcome::Applied => return Removal::Removed,
                EditOutcome::Shortened(caret) => return Removal::Shortened(caret),
                // A late Backspace would delete at the restored caret.
                EditOutcome::Unconfirmed if self.deletion == Deletion::Backspace => {
                    return Removal::Unconfirmed;
                }
                EditOutcome::Unconfirmed => outcome = Removal::Unconfirmed,
                EditOutcome::Refused | EditOutcome::Failed => {}
            }
        }
        undo.refused("deletion no longer safe");
        // The field can apply the selection after the write times out.
        let restore_by = now() + RESTORE_BUDGET;
        if read(Read::SettledSelection(self.range), restore_by) && now() < restore_by {
            edit(Edit::Restore(caret), restore_by);
        }
        outcome
    }

    fn matches(&self, mut compare: impl FnMut(cf::Range, &str) -> bool) -> bool {
        if self.range.len <= UNITS_PER_READ {
            return compare(self.range, &self.text);
        }
        let mut range = cf::Range {
            loc: self.range.loc,
            len: 0,
        };
        let mut start = 0;
        for (offset, character) in self.text.char_indices() {
            let units = character.len_utf16() as cf::Index;
            if range.len + units > UNITS_PER_READ {
                if !compare(range, &self.text[start..offset]) {
                    return false;
                }
                range.loc += range.len;
                range.len = 0;
                start = offset;
            }
            range.len += units;
        }
        compare(range, &self.text[start..])
    }
}

fn remaining_length(field: &ax::UiElement, caret: cf::Range, until: Instant) -> Option<i64> {
    let length = element::field_length(field, until).ok()?;
    // An empty VS Code editor exposes a newline instead of an empty range.
    if length == 1 && caret.loc == 0 && caret.len == 0 {
        element::limit(field, until).ok()?;
        if element::string_for_range(field, 0, 1)? == "\n" {
            return Some(0);
        }
    }
    Some(length)
}

fn await_caret(field: &ax::UiElement, caret: cf::Range, until: Instant) -> bool {
    while Instant::now() < until {
        match element::selection(field, until) {
            Ok(selection) if selection == caret => return true,
            Ok(_) => thread::sleep(SELECTION_WAIT_SLICE),
            Err(_) => return false,
        }
    }
    false
}

fn matches_units(text: &cf::String, units: cf::Index, expected: &str) -> bool {
    text.len() == units
        && (0..units)
            .map(|index| text.character_at_index(index))
            .eq(expected.encode_utf16())
}

fn single_selection(field: &ax::UiElement, expected: cf::Range, deadline: Instant) -> Option<bool> {
    element::limit(field, deadline).ok()?;
    // AXSelectedTextRange alone can describe only the primary selection.
    match field.attr_value(ax::attr::selected_text_ranges()) {
        Ok(ranges) => {
            let mut ranges = element::items(&ranges)?;
            if element::ax_value(ranges.next()?)?.cf_range()? != expected || ranges.next().is_some()
            {
                return Some(false);
            }
        }
        Err(error) if element::is_absent(error) => {}
        Err(_) => return None,
    }
    Some(element::selection(field, deadline).ok()? == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn focus(pid: i32, loc: cf::Index) -> caret::Focus {
        caret::Focus {
            application: ax::UiElement::with_app_pid(pid),
            element: ax::UiElement::with_app_pid(pid),
            shown: caret::ShownCaret::Selection(cf::Range { loc, len: 0 }),
        }
    }

    pub(super) fn posted() -> DictationUndo {
        let undo = watching();
        undo.before_post_with(1, &focus(1, 7), || Ok(Deletion::SelectedText))
            .unwrap();
        undo.posted("At 𝄞");
        undo
    }

    pub(super) fn undo_taken() -> DictationUndo {
        let undo = DictationUndo::default();
        *undo.0.candidate.lock().unwrap() = Candidate::Verifying { field: None };
        undo
    }

    fn watching() -> DictationUndo {
        let undo = DictationUndo::default();
        undo.watching(Watch::for_test());
        undo
    }

    #[test]
    fn a_field_without_a_readable_caret_never_starts_undo() {
        let undo = watching();
        let mut field = focus(1, 0);
        field.shown = caret::ShownCaret::Unknown;
        undo.before_post_with(1, &field, || panic!("no text range to replace"))
            .unwrap();
        assert!(undo.is_discarded());
    }

    #[test]
    fn an_unsupported_field_never_claims_undo_even_for_a_later_segment() {
        let undo = watching();
        undo.before_post_with(1, &focus(1, 7), || Err(Ineligible::Field("no")))
            .unwrap();
        assert!(undo.is_discarded());
        undo.posted("At ");
        undo.before_post_with(1, &focus(1, 10), || Ok(Deletion::SelectedText))
            .unwrap();
        undo.posted("noon");
        assert_eq!(undo.undo(), UndoOutcome::Refused);
    }

    #[test]
    fn a_discard_during_a_post_releases_the_text_and_observer_on_unlock() {
        let undo = posted();
        undo.update(|candidate| {
            let Candidate::Tracking(insertion) = candidate else {
                panic!("missing insertion")
            };
            undo.discard();
            insertion.append(" more").unwrap();
        });
        assert!(matches!(
            *undo.0.candidate.lock().unwrap(),
            Candidate::Discarded
        ));
    }

    #[test]
    fn an_observer_that_starts_after_typing_cannot_undo_a_suffix() {
        let undo = DictationUndo::default();
        undo.before_post_with(1, &focus(1, 7), || Ok(Deletion::SelectedText))
            .unwrap();
        undo.posted("At ");
        assert!(!undo.watching(Watch::for_test()));
        undo.before_post_with(1, &focus(1, 10), || Ok(Deletion::SelectedText))
            .unwrap();
        undo.posted("noon");
        assert!(undo.take().is_none());
    }

    fn take_insertion(undo: &DictationUndo) -> Insertion {
        let Candidate::Tracking(insertion) = undo.take().unwrap() else {
            panic!("missing insertion")
        };
        insertion
    }

    #[test]
    fn a_key_or_click_ends_undo_only_where_a_moved_caret_leaves_no_trace() {
        for (candidate, ends) in [
            (Candidate::CapturingTerminal, true),
            (Candidate::Watching(Watch::for_test()), false),
        ] {
            let undo = DictationUndo::default();
            *undo.0.candidate.lock().unwrap() = candidate;
            assert_eq!(undo.before_passing(), ends);
            assert_eq!(undo.is_discarded(), ends);
        }
    }

    #[test]
    fn a_phone_return_and_undo_cannot_both_edit_the_field() {
        let submitted = posted();
        assert!(submitted.reserve_return().is_some());
        assert!(submitted.take().is_none());

        let verifying = posted();
        let _insertion = take_insertion(&verifying);
        assert!(verifying.reserve_return().is_some());
        assert!(!verifying.reserve_edit());

        let removed = posted();
        let _insertion = take_insertion(&removed);
        assert!(removed.reserve_edit());
        removed.discard();
        assert!(removed.reserve_return().is_none());
    }

    #[test]
    fn bursts_and_the_closing_space_form_one_utf16_range() {
        let undo = posted();
        undo.before_post_with(1, &focus(1, 12), || panic!("already tracked"))
            .unwrap();
        undo.posted(" noon");
        undo.before_post_with(1, &focus(1, 17), || panic!("already tracked"))
            .unwrap();
        undo.posted(" ");
        let insertion = take_insertion(&undo);
        assert!(undo.take().is_none());
        let caret = cf::Range { loc: 18, len: 0 };
        let selection = Cell::new(caret);
        let checked = Cell::new(false);
        let range = cf::Range { loc: 7, len: 11 };
        let now = Instant::now();
        let removed = insertion.remove_with(
            &undo,
            now + EDIT_BUDGET,
            || now,
            |read, _| match read {
                Read::Focus => true,
                Read::Selection(expected) | Read::SettledSelection(expected) => {
                    expected == selection.get()
                }
                Read::Text => insertion.matches(|actual, expected| {
                    assert_eq!(actual, range);
                    checked.set(true);
                    matches_units(&cf::String::from_str("At 𝄞 noon "), actual.len, expected)
                }),
            },
            |edit, _| {
                assert!(checked.get());
                match edit {
                    Edit::Select(selected) => selection.set(selected),
                    Edit::Delete => assert_eq!(selection.get(), range),
                    Edit::Restore(_) => panic!("the deletion succeeded"),
                }
                EditOutcome::Applied
            },
        );
        assert_eq!(removed, Removal::Removed);
    }

    #[test]
    fn undo_requires_the_exact_formatting_seen_while_typing() {
        let undo = watching();
        undo.before_post_with(1, &focus(1, 7), || Ok(Deletion::SelectedText))
            .unwrap();
        undo.posted("it");
        undo.posted("'s ");
        let mut insertion = take_insertion(&undo);
        let (caret, range, offset) = insertion.formatting_range().unwrap();
        assert_eq!(range, cf::Range { loc: 7, len: 5 });
        insertion.observe_formatting(offset, "It’s ");
        assert_eq!(insertion.caret(), Some(caret));
        assert!(insertion.formatting_range().is_none());
        for (actual, verified) in [
            ("It’s ", true),
            ("it's ", false),
            ("It‘s ", false),
            ("Its! ", false),
        ] {
            assert_eq!(
                insertion.matches(|r, expected| matches_units(
                    &cf::String::from_str(actual),
                    r.len,
                    expected
                )),
                verified
            );
        }
    }

    #[test]
    fn observed_edits_cannot_replace_words_or_change_the_range() {
        let mut insertion = take_insertion(&posted());
        insertion.append(" 'home'").unwrap();
        let (caret, range, offset) = insertion.formatting_range().unwrap();
        assert_eq!(range, cf::Range { loc: 13, len: 6 });
        for changed in ["‘hope’", "‘Home’", "‘home’!", "‘hom’"] {
            insertion.observe_formatting(offset, changed);
            assert_eq!(insertion.text, "At 𝄞 'home'");
        }
        insertion.observe_formatting(offset, "‘home’");
        assert_eq!(insertion.text, "At 𝄞 ‘home’");
        assert_eq!(insertion.caret(), Some(caret));
    }

    #[test]
    fn reads_stay_inside_the_insertion_without_splitting_a_surrogate_pair() {
        let mut insertion = take_insertion(&posted());
        let padding = "x".repeat(UNITS_PER_READ as usize - 6);
        insertion.append(&padding).unwrap();
        insertion.append("𝄞end").unwrap();
        let first = cf::String::from_str(&format!("At 𝄞{padding}"));
        let last = cf::String::from_str("𝄞end");
        let mut reads = Vec::new();
        assert!(insertion.matches(|range, expected| {
            reads.push(range);
            let text = if range.loc == 7 { &first } else { &last };
            matches_units(text, range.len, expected)
        }));
        assert_eq!(
            reads,
            [
                cf::Range {
                    loc: 7,
                    len: UNITS_PER_READ - 1
                },
                cf::Range {
                    loc: 7 + UNITS_PER_READ - 1,
                    len: 5
                },
            ]
        );
        assert!(!insertion.matches(|range, expected| {
            range.loc == 7 || matches_units(&cf::String::from_str("𝄞and"), range.len, expected)
        }));
    }

    #[test]
    fn another_field_a_moved_caret_or_a_selection_spends_the_whole_press() {
        let mut selected = focus(1, 12);
        selected.shown = caret::ShownCaret::Selection(cf::Range { loc: 12, len: 2 });
        for (changed, reason) in [
            (focus(2, 12), "field changed between posts"),
            (focus(1, 13), "caret mismatch between posts"),
            (selected, "selection not empty before post"),
        ] {
            let undo = posted();
            undo.before_post_with(1, &changed, || panic!("already tracked"))
                .unwrap();
            undo.posted("more");
            assert_eq!(undo.undo(), UndoOutcome::Refused);
            assert_eq!(undo.0.refusal.get(), Some(&reason));
        }
    }

    #[test]
    fn only_a_caret_still_inside_the_typed_text_is_waited_for() {
        let undo = posted();
        let at = |loc, len| Some(cf::Range { loc, len });
        for lagging in [7, 11] {
            assert_eq!(undo.lagging_caret(at(lagging, 0)), at(12, 0));
        }
        for settled in [at(6, 0), at(12, 0), at(13, 0), at(8, 2), None] {
            assert_eq!(undo.lagging_caret(settled), None);
        }
    }

    #[test]
    fn a_same_length_edit_or_lost_focus_prevents_selection() {
        let now = Instant::now();
        for focused in [true, false] {
            let undo = posted();
            let insertion = take_insertion(&undo);
            let result = insertion.remove_with(
                &undo,
                now + EDIT_BUDGET,
                || now,
                |read, _| match read {
                    Read::Focus => focused,
                    Read::Selection(_) | Read::SettledSelection(_) => true,
                    Read::Text => {
                        !focused
                            || insertion.matches(|range, expected| {
                                matches_units(&cf::String::from_str("It 𝄞"), range.len, expected)
                            })
                    }
                },
                |_, _| panic!("the original words are no longer verified"),
            );
            assert_eq!(result, Removal::Refused);
            let reason = if focused {
                "text mismatch"
            } else {
                "focus lost during verification"
            };
            assert_eq!(undo.0.refusal.get(), Some(&reason));
        }
    }

    #[test]
    fn a_return_or_timeout_during_verification_prevents_selection() {
        let start = Instant::now();
        let deadline = start + EDIT_BUDGET;
        for expired in [false, true] {
            let undo = posted();
            let insertion = take_insertion(&undo);
            let now = Cell::new(start);
            let result = insertion.remove_with(
                &undo,
                deadline,
                || now.get(),
                |read, until| {
                    assert_eq!(until, deadline);
                    if matches!(read, Read::Text) {
                        if expired {
                            now.set(deadline);
                        } else {
                            assert!(undo.reserve_return().is_some());
                        }
                    }
                    true
                },
                |_, _| panic!("the edit is no longer valid"),
            );
            assert_eq!(result, Removal::Refused);
        }
    }

    #[test]
    fn a_read_cut_short_by_the_deadline_names_the_deadline() {
        let start = Instant::now();
        let deadline = start + VERIFY_BUDGET;
        let undo = posted();
        let insertion = take_insertion(&undo);
        let now = Cell::new(start);
        let result = insertion.remove_with(
            &undo,
            deadline,
            || now.get(),
            |read, _| match read {
                Read::Selection(_) | Read::SettledSelection(_) => {
                    now.set(deadline);
                    false
                }
                Read::Focus | Read::Text => true,
            },
            |_, _| panic!("verification never finished"),
        );
        assert_eq!(result, Removal::Refused);
        assert_eq!(undo.0.refusal.get(), Some(&"verification deadline expired"));
    }

    #[test]
    fn a_selection_notification_before_the_wait_is_not_lost() {
        let undo = posted();
        let insertion = take_insertion(&undo);
        assert!(undo.reserve_edit());
        let caret = insertion.caret().unwrap();
        let selection = Cell::new(caret);
        let observed = undo.await_selection(
            Instant::now() + EDIT_BUDGET,
            caret,
            Edit::Select(insertion.range),
            || {
                let current = selection.replace(insertion.range);
                if current == caret {
                    undo.selection_changed();
                }
                Some(current)
            },
        );
        assert_eq!(observed, Some(insertion.range));
    }

    #[test]
    fn only_our_own_selection_is_restored_after_a_failed_edit() {
        enum Change {
            LostFocus,
            ManualSelection,
            ChangedText,
            Discarded,
            SelectionFailed,
            DeletionFailed,
        }
        use Change::*;
        for change in [
            LostFocus,
            ManualSelection,
            ChangedText,
            Discarded,
            SelectionFailed,
            DeletionFailed,
        ] {
            let undo = posted();
            let insertion = take_insertion(&undo);
            let caret = cf::Range { loc: 12, len: 0 };
            let manual = cf::Range { loc: 1, len: 2 };
            let selection = Cell::new(caret);
            let now = Instant::now();
            let result = insertion.remove_with(
                &undo,
                now + EDIT_BUDGET,
                || now,
                |read, _| match read {
                    Read::Focus => selection.get() == caret || !matches!(change, LostFocus),
                    Read::Selection(expected) | Read::SettledSelection(expected) => {
                        selection.get() == expected
                    }
                    Read::Text if selection.get() == caret => true,
                    Read::Text if matches!(change, Discarded) => {
                        undo.discard();
                        true
                    }
                    Read::Text => !matches!(change, ChangedText),
                },
                |edit, _| {
                    match edit {
                        Edit::Select(range) => {
                            selection.set(if matches!(change, ManualSelection) {
                                manual
                            } else {
                                range
                            });
                            if matches!(change, SelectionFailed) {
                                return EditOutcome::Failed;
                            }
                        }
                        Edit::Restore(range) => selection.set(range),
                        Edit::Delete if matches!(change, DeletionFailed) => {
                            return EditOutcome::Failed;
                        }
                        Edit::Delete => panic!("the original text is no longer verified"),
                    }
                    EditOutcome::Applied
                },
            );
            assert_eq!(result, Removal::MaybeSelected);
            assert_eq!(
                selection.get(),
                if matches!(change, ManualSelection) {
                    manual
                } else {
                    caret
                }
            );
        }
    }

    #[test]
    fn an_expired_edit_has_one_separate_budget_to_check_and_restore() {
        for expired in [false, true] {
            let undo = posted();
            let insertion = take_insertion(&undo);
            let caret = insertion.caret().unwrap();
            let selection = Cell::new(caret);
            let now = Cell::new(Instant::now());
            let deadline = now.get() + EDIT_BUDGET;
            let restore_by = deadline + RESTORE_BUDGET;
            let result = insertion.remove_with(
                &undo,
                deadline,
                || now.get(),
                |read, until| {
                    if now.get() >= deadline {
                        assert_eq!(until, restore_by);
                        now.set(if expired {
                            restore_by
                        } else {
                            restore_by - Duration::from_millis(1)
                        });
                    } else {
                        assert_eq!(until, deadline);
                    }
                    match read {
                        Read::Selection(expected) | Read::SettledSelection(expected) => {
                            selection.get() == expected
                        }
                        Read::Focus | Read::Text => true,
                    }
                },
                |edit, until| {
                    match edit {
                        Edit::Select(range) => {
                            assert_eq!(until, deadline);
                            selection.set(range);
                            now.set(deadline);
                        }
                        Edit::Restore(range) => {
                            assert_eq!(until, restore_by);
                            selection.set(range);
                        }
                        Edit::Delete => panic!("editing deadline expired"),
                    }
                    EditOutcome::Applied
                },
            );
            assert_eq!(result, Removal::MaybeSelected);
            assert_eq!(
                selection.get(),
                if expired { insertion.range } else { caret }
            );
        }
    }

    #[test]
    fn a_sent_deletion_has_its_own_budget_to_confirm() {
        let undo = posted();
        let insertion = take_insertion(&undo);
        let selection = Cell::new(insertion.caret().unwrap());
        let now = Cell::new(Instant::now());
        let deadline = now.get() + EDIT_BUDGET;
        let result = insertion.remove_with(
            &undo,
            deadline,
            || now.get(),
            |read, _| match read {
                Read::Selection(expected) | Read::SettledSelection(expected) => {
                    selection.get() == expected
                }
                Read::Focus | Read::Text => true,
            },
            |edit, until| {
                match edit {
                    Edit::Select(range) => {
                        selection.set(range);
                        now.set(deadline - Duration::from_millis(1));
                    }
                    Edit::Delete => assert_eq!(until, now.get() + EDIT_BUDGET),
                    Edit::Restore(_) => panic!("the deletion was confirmed"),
                }
                EditOutcome::Applied
            },
        );
        assert_eq!(result, Removal::Removed);
    }

    #[test]
    fn a_backspace_that_may_still_land_never_moves_the_caret() {
        let undo = posted();
        let mut insertion = take_insertion(&undo);
        insertion.deletion = Deletion::Backspace;
        let selection = Cell::new(insertion.caret().unwrap());
        let now = Instant::now();
        let removal = insertion.remove_with(
            &undo,
            now + VERIFY_BUDGET,
            || now,
            |read, _| match read {
                Read::Selection(expected) | Read::SettledSelection(expected) => {
                    selection.get() == expected
                }
                Read::Focus | Read::Text => true,
            },
            |edit, until| match edit {
                Edit::Select(range) => {
                    selection.set(range);
                    EditOutcome::Applied
                }
                Edit::Delete => {
                    assert_eq!(until, now + KEY_BUDGET);
                    EditOutcome::Unconfirmed
                }
                Edit::Restore(_) => panic!("a late Backspace would delete elsewhere"),
            },
        );
        assert_eq!(removal, Removal::Unconfirmed);
    }

    #[test]
    fn an_ignored_selection_leaves_the_rest_of_the_text_to_remove() {
        let mut insertion = take_insertion(&posted());
        let caret = |loc| cf::Range { loc, len: 0 };
        for unexpected in [6, 11, 12] {
            assert!(!insertion.shorten(caret(unexpected)));
            assert_eq!(insertion.text, "At 𝄞");
        }
        assert!(insertion.shorten(caret(10)));
        assert_eq!(insertion.text, "At ");
        assert_eq!(insertion.caret(), Some(caret(10)));
    }

    #[test]
    fn changed_focus_refuses_the_post_not_just_undo() {
        let undo = watching();
        assert_eq!(
            undo.before_post_with(1, &focus(1, 0), || Err(Ineligible::FocusMoved("moved"))),
            Err("moved")
        );
        assert!(undo.is_discarded());
    }

    #[test]
    fn interrupt_stops_selection_but_still_observes_a_dispatched_deletion() {
        let undo = posted();
        let insertion = take_insertion(&undo);
        assert!(undo.reserve_edit());
        undo.discard();
        let until = Instant::now() + EDIT_BUDGET;
        let caret = cf::Range { loc: 7, len: 0 };
        assert_eq!(
            undo.await_selection(until, insertion.range, Edit::Delete, || Some(caret)),
            Some(caret)
        );
        assert_eq!(
            undo.await_selection(until, caret, Edit::Select(insertion.range), || Some(
                insertion.range
            )),
            None
        );
    }

    #[test]
    fn a_moved_caret_alone_does_not_prove_a_full_or_partial_deletion() {
        let insertion = take_insertion(&posted());
        for (loc, after) in [(7, 15), (10, 18)] {
            let caret = cf::Range { loc, len: 0 };
            assert!(insertion.deleted_suffix(caret, 20, Some(after)));
            assert!(!insertion.deleted_suffix(caret, 20, Some(20)));
            assert!(!insertion.deleted_suffix(caret, 20, None));
        }
    }

    /// Set `ARIA_LIVE_PID` to the frontmost app's PID. Focus an empty scratch field.
    #[test]
    #[ignore = "types into the app in ARIA_LIVE_PID"]
    fn live_undo_removes_a_dictation_from_a_real_field() {
        use crate::delivery::{OutputMode, TextDelivery};

        let process: u32 = std::env::var("ARIA_LIVE_PID").unwrap().parse().unwrap();
        let in_front = || assert!(in_front(process), "the app must stay in front");
        in_front();
        let app = ax::UiElement::with_app_pid(process as i32);
        let field = element::focused_element(&app, Instant::now() + VERIFY_BUDGET).unwrap();
        let length = || {
            let until = Instant::now() + VERIFY_BUDGET;
            remaining_length(&field, element::selection(&field, until).unwrap(), until).unwrap()
        };
        assert_eq!(length(), 0, "use an empty scratch field");
        let delivery = super::super::MacOsTextDelivery::new(
            Duration::from_secs(2),
            super::super::InputMethod::default(),
        )
        .unwrap();
        let mut prepared = delivery.prepare(OutputMode::Insert, || false).unwrap();
        let undo = DictationUndo::default();
        delivery.track_undo(&mut prepared, &undo);
        thread::sleep(watch::START_BUDGET);
        for words in ["it's ", "a ", "live test"] {
            in_front();
            assert!(
                element::focused_element(&app, Instant::now() + VERIFY_BUDGET)
                    .unwrap()
                    .equal(&field)
            );
            delivery
                .deliver_segment(&prepared, words, || false)
                .unwrap();
            let landed = Instant::now() + Duration::from_secs(2);
            while delivery.insertion_pending(&prepared) && Instant::now() < landed {
                thread::sleep(SELECTION_WAIT_SLICE);
            }
        }
        assert_eq!(length(), 16);
        thread::sleep(Duration::from_millis(600));
        in_front();
        assert_eq!(
            undo.undo(),
            UndoOutcome::Removed,
            "{:?}",
            undo.0.refusal.get()
        );
        assert_eq!(length(), 0);
    }
}
