use std::fmt;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax, cf};
use objc2::rc::autoreleasepool;

use super::{caret, element, insertable, observe};
use crate::delivery::{MAX_TEXT_BYTES, UndoOutcome};

mod tmux;
mod watch;
use tmux::TmuxInsertion;
use watch::Watch;

const EDIT_BUDGET: Duration = Duration::from_millis(100);
const SELECTION_WAIT_SLICE: Duration = Duration::from_millis(10);

fn in_front(process: u32) -> bool {
    super::frontmost_process().ok() == Some(process) && !super::secure_input_enabled()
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
    selection_changed: Condvar,
}

#[derive(Default)]
enum Candidate {
    #[default]
    Empty,
    Watching(Watch),
    CapturingTmux,
    Tracking(Insertion),
    TrackingTmux(Box<TmuxInsertion>),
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
    range: cf::Range,
    text: String,
}

impl DictationUndo {
    pub(super) fn prepare(&self, process: u32) {
        if !self.is_discarded() {
            Watch::start(process, self);
        }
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

    pub(super) fn reserve_return(&self) -> bool {
        self.update(|candidate| {
            if matches!(candidate, Candidate::Removing { .. }) {
                return false;
            }
            self.0.cancel.cancel();
            *candidate = Candidate::Discarded;
            self.0.selection_changed.notify_one();
            true
        })
    }

    fn reserve_edit(&self) -> bool {
        self.update(|candidate| {
            if self.is_discarded() {
                return false;
            }
            let Candidate::Verifying { field } = candidate else {
                return false;
            };
            let field = field.as_ref().map(|tracked| tracked.retained());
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
            Candidate::Watching(_) | Candidate::CapturingTmux => true,
            Candidate::Tracking(insertion) => insertion.field.equal(element),
            Candidate::TrackingTmux(insertion) => insertion.matches_field(element),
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
    fn value_changed(&self, field: &ax::UiElement) {
        let Some((process, (caret, range, offset))) = self.update(|candidate| match candidate {
            Candidate::Tracking(insertion) if insertion.field.equal(field) => {
                Some((insertion.process, insertion.formatting_range()?))
            }
            _ => None,
        }) else {
            return;
        };
        let deadline = Instant::now() + EDIT_BUDGET;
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
        read: impl Fn() -> Option<cf::Range>,
    ) -> Option<cf::Range> {
        while !self.is_discarded() && Instant::now() < deadline {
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
                    ) && !self.is_discarded()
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
        if let Ok(mut candidate) = self.0.candidate.try_lock() {
            if !matches!(*candidate, Candidate::Removing { .. }) {
                *candidate = Candidate::Discarded;
            }
            self.0.selection_changed.notify_one();
            return;
        }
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
        focus: &caret::Focus,
        deadline: Instant,
    ) -> Result<(), caret::Refusal> {
        self.before_post_with(process, focus, || {
            let until = deadline.min(Instant::now() + EDIT_BUDGET);
            // Web editors can report writable selected text yet ignore the replacement.
            let web = element::has_ancestor(
                &focus.element,
                &focus.application,
                |role| role == "AXWebArea",
                until,
            );
            let eligible = match web {
                Ok(true) => self.refused("web editor"),
                Err(reason) => self.refused(reason),
                Ok(false) => {
                    element::can_replace_selection(&focus.element, until)
                        || self.refused("selection not writable before typing")
                }
            };
            if !eligible {
                return Ok(false);
            }
            if element::selection(&focus.element, deadline).ok() != focus.selection() {
                return Err(caret::Refusal::Unreadable(
                    "selection changed during the read",
                ));
            }
            focus.check_focus(deadline)?;
            Ok(true)
        })
    }

    fn before_post_with(
        &self,
        process: u32,
        focus: &caret::Focus,
        eligible: impl FnOnce() -> Result<bool, caret::Refusal>,
    ) -> Result<(), caret::Refusal> {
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
        if self.update(|candidate| !matches!(candidate, Candidate::Tracking(_))) && !eligible()? {
            self.discard_for("unsupported field");
            return Ok(());
        }
        self.update(|candidate| {
            match std::mem::replace(candidate, Candidate::Discarded) {
                Candidate::Watching(watch) => {
                    *candidate = Candidate::Tracking(Insertion {
                        _watch: watch,
                        process,
                        field: focus.element.retained(),
                        range: selection,
                        text: String::new(),
                    });
                }
                Candidate::Tracking(insertion) => {
                    if insertion.process != process || !insertion.field.equal(&focus.element) {
                        self.discard_for("field changed between posts");
                    } else if insertion.caret() != Some(selection) {
                        self.discard_for("caret mismatch between posts");
                    } else {
                        *candidate = Candidate::Tracking(insertion);
                    }
                }
                removing @ Candidate::Removing { .. } => *candidate = removing,
                // A late observer cannot vouch for the first post.
                _ => self.discard_for("observer not ready at first post"),
            }
        });
        Ok(())
    }

    pub(super) fn before_tmux_post(&self, process: u32, pane: &super::paste::TmuxPane) {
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
                        std::mem::replace(candidate, Candidate::CapturingTmux)
                    else {
                        unreachable!()
                    };
                    Some(watch)
                }
                Candidate::TrackingTmux(_) | Candidate::Removing { .. } => None,
                _ => {
                    self.discard_for("observer not ready at first post");
                    None
                }
            }
        });
        let Some(watch) = watch else {
            return;
        };
        let deadline = Instant::now() + tmux::INITIAL_CAPTURE_BUDGET;
        match TmuxInsertion::capture_initial(watch, process, pane, deadline, self.cancel()) {
            Ok(insertion) => {
                self.update(|candidate| {
                    if !self.is_discarded() && matches!(candidate, Candidate::CapturingTmux) {
                        *candidate = Candidate::TrackingTmux(Box::new(insertion));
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
            Candidate::TrackingTmux(insertion) => {
                if let Err(reason) = insertion.append(text) {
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
                Candidate::TrackingTmux(insertion) if insertion.has_text() => insertion.field(),
                #[cfg(feature = "test-util")]
                Candidate::TestField(..) => None,
                _ => return None,
            };
            Some(std::mem::replace(candidate, Candidate::Verifying { field }))
        })
    }

    pub fn undo(&self) -> UndoOutcome {
        let removed = match self.take() {
            Some(Candidate::Tracking(insertion)) => autoreleasepool(|_| insertion.remove(self)),
            Some(Candidate::TrackingTmux(insertion)) => autoreleasepool(|_| insertion.remove(self)),
            #[cfg(feature = "test-util")]
            Some(Candidate::TestField(field, text)) => {
                let mut value = field.lock().unwrap();
                if !value.ends_with(&text) || !self.reserve_edit() {
                    return UndoOutcome::Refused;
                }
                let start = value.len() - text.len();
                value.truncate(start);
                true
            }
            _ => self.refused("no tracked insertion or interrupted by input"),
        };
        if removed {
            tracing::info!("dictation undo removed text");
            UndoOutcome::Removed
        } else {
            let reason = self.0.refusal.get().copied().unwrap_or("edit interrupted");
            tracing::info!(reason, "dictation undo kept text");
            UndoOutcome::Refused
        }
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
    Text,
}

#[derive(Clone, Copy)]
enum Edit {
    Select(cf::Range),
    Delete,
    Restore(cf::Range),
}

enum Write {
    Refused,
    Failed,
    Applied,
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

    fn remove(&self, undo: &DictationUndo) -> bool {
        // Refreshing trust can wait on a helper. Never do it between an AX
        // selection check and the write that depends on it.
        if insertable(observe()).ok() != Some(self.process) {
            return undo.refused("target not available at undo");
        }
        let deadline = Instant::now() + EDIT_BUDGET;
        let mut focus = match caret::read_focus(self.process, deadline) {
            Ok(focus) => focus,
            Err(error) => return undo.refused(error.reason()),
        };
        let Some(caret) = focus.selection() else {
            return undo.refused("caret unreadable at undo");
        };
        if !focus.element.equal(&self.field) {
            return undo.refused("field changed at undo");
        }
        if Some(caret) != self.caret() {
            return undo.refused("caret mismatch at undo");
        }
        if !element::can_replace_selection(&self.field, deadline) {
            return undo.refused("selection not writable at undo");
        }
        self.remove_with(
            undo,
            deadline,
            Instant::now,
            |read, until| match read {
                Read::Focus => {
                    in_front(self.process)
                        && element::focused_element(&focus.application, until)
                            .is_ok_and(|field| field.equal(&self.field))
                }
                Read::Selection(range) => single_selection(&self.field, range, until),
                Read::Text => self.matches(|range, expected| {
                    if undo.is_discarded()
                        || !in_front(self.process)
                        || element::limit(&self.field, until).is_err()
                    {
                        return undo.refused("field unavailable during range read");
                    }
                    let value = element::parameterized(
                        &self.field,
                        ax::param_attr::string_for_range(),
                        &ax::Value::with_cf_range(&range),
                    );
                    let Some(text) = value.as_ref().and_then(|value| value.try_as_string()) else {
                        return undo.refused("range unreadable");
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
                    return Write::Refused;
                }
                let result = match edit {
                    Edit::Select(range) | Edit::Restore(range) => focus.element.set_attr(
                        ax::attr::selected_text_range(),
                        &ax::Value::with_cf_range(&range),
                    ),
                    Edit::Delete => focus
                        .element
                        .set_attr(ax::attr::selected_text(), cf::str!(c"")),
                };
                if result.is_err() {
                    undo.refused(match edit {
                        Edit::Select(_) => "selection write failed",
                        Edit::Delete => "deletion write failed",
                        Edit::Restore(_) => "caret restoration failed",
                    });
                    return Write::Failed;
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
                    Edit::Restore(_) => return Write::Applied,
                };
                if undo.await_selection(until, previous, || {
                    element::selection(&self.field, until).ok()
                }) == Some(expected)
                {
                    Write::Applied
                } else {
                    undo.refused(match edit {
                        Edit::Select(_) => "selection not confirmed",
                        Edit::Delete => "deletion not confirmed",
                        Edit::Restore(_) => unreachable!(),
                    });
                    Write::Failed
                }
            },
        )
    }

    fn remove_with(
        &self,
        undo: &DictationUndo,
        deadline: Instant,
        now: impl Fn() -> Instant,
        read: impl Fn(Read, Instant) -> bool,
        mut edit: impl FnMut(Edit, Instant) -> Write,
    ) -> bool {
        let Some(caret) = self.caret() else {
            return false;
        };
        let active = || {
            (!undo.is_discarded() || undo.refused("interrupted during verification"))
                && (now() < deadline || undo.refused("verification deadline expired"))
        };
        let current = |range| {
            active()
                && (read(Read::Focus, deadline) || undo.refused("focus lost during verification"))
                && (read(Read::Selection(range), deadline)
                    || undo.refused("selection mismatch during verification"))
                && active()
        };
        let verified = |range| {
            current(range)
                && (read(Read::Text, deadline) || undo.refused("text mismatch"))
                && current(range)
        };
        if !verified(caret) || !undo.reserve_edit() || !current(caret) {
            return false;
        }
        let selected = match edit(Edit::Select(self.range), deadline) {
            Write::Refused => return undo.refused("selection no longer safe"),
            Write::Failed => false,
            Write::Applied => true,
        };
        if selected
            && verified(self.range)
            && matches!(edit(Edit::Delete, deadline), Write::Applied)
        {
            return true;
        }
        undo.refused("deletion no longer safe");
        // A failed AX write may still have selected our range. The retained
        // field can keep that selection even after another app takes focus.
        let restore_by = now() + EDIT_BUDGET;
        if read(Read::Selection(self.range), restore_by) && now() < restore_by {
            edit(Edit::Restore(caret), restore_by);
        }
        false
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

fn matches_units(text: &cf::String, units: cf::Index, expected: &str) -> bool {
    text.len() == units
        && (0..units)
            .map(|index| text.character_at_index(index))
            .eq(expected.encode_utf16())
}

fn single_selection(field: &ax::UiElement, expected: cf::Range, deadline: Instant) -> bool {
    if element::limit(field, deadline).is_err() {
        return false;
    }
    // AXSelectedTextRange alone can describe only the primary selection.
    match field.attr_value(ax::attr::selected_text_ranges()) {
        Ok(ranges) => {
            let Some(mut ranges) = element::items(&ranges) else {
                return false;
            };
            if ranges
                .next()
                .and_then(element::ax_value)
                .and_then(ax::Value::cf_range)
                != Some(expected)
                || ranges.next().is_some()
            {
                return false;
            }
        }
        Err(error) if error == ax::err::ATTR_UNSUPPORTED => {}
        Err(_) => return false,
    }
    element::selection(field, deadline) == Ok(expected)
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
        let undo = DictationUndo::default();
        undo.watching(Watch::for_test());
        undo.before_post_with(1, &focus(1, 7), || Ok(true)).unwrap();
        undo.posted("At 𝄞");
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
        undo.before_post_with(1, &focus(1, 7), || Ok(false))
            .unwrap();
        assert!(undo.is_discarded());
        undo.posted("At ");
        undo.before_post_with(1, &focus(1, 10), || Ok(true))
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
        undo.before_post_with(1, &focus(1, 7), || Ok(true)).unwrap();
        undo.posted("At ");
        assert!(!undo.watching(Watch::for_test()));
        undo.before_post_with(1, &focus(1, 10), || Ok(true))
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
    fn a_phone_return_and_undo_cannot_both_edit_the_field() {
        let submitted = posted();
        assert!(submitted.reserve_return());
        assert!(submitted.take().is_none());

        let verifying = posted();
        let _insertion = take_insertion(&verifying);
        assert!(verifying.reserve_return());
        assert!(!verifying.reserve_edit());

        let removed = posted();
        let _insertion = take_insertion(&removed);
        assert!(removed.reserve_edit());
        removed.discard();
        assert!(!removed.reserve_return());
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
                Read::Selection(expected) => expected == selection.get(),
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
                Write::Applied
            },
        );
        assert!(removed);
    }

    #[test]
    fn undo_requires_the_exact_formatting_seen_while_typing() {
        let undo = watching();
        undo.before_post_with(1, &focus(1, 7), || Ok(true)).unwrap();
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
    fn a_same_length_edit_or_lost_focus_prevents_selection() {
        let now = Instant::now();
        for focused in [true, false] {
            let undo = posted();
            let insertion = take_insertion(&undo);
            assert!(!insertion.remove_with(
                &undo,
                now + EDIT_BUDGET,
                || now,
                |read, _| match read {
                    Read::Focus => focused,
                    Read::Selection(_) => true,
                    Read::Text =>
                        !focused
                            || insertion.matches(|range, expected| {
                                matches_units(&cf::String::from_str("It 𝄞"), range.len, expected)
                            }),
                },
                |_, _| panic!("the original words are no longer verified"),
            ));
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
            assert!(!insertion.remove_with(
                &undo,
                deadline,
                || now.get(),
                |read, until| {
                    assert_eq!(until, deadline);
                    if matches!(read, Read::Text) {
                        if expired {
                            now.set(deadline);
                        } else {
                            assert!(undo.reserve_return());
                        }
                    }
                    true
                },
                |_, _| panic!("the edit is no longer valid"),
            ));
        }
    }

    #[test]
    fn a_selection_notification_before_the_wait_is_not_lost() {
        let undo = posted();
        let insertion = take_insertion(&undo);
        assert!(undo.reserve_edit());
        let caret = insertion.caret().unwrap();
        let selection = Cell::new(caret);
        let observed = undo.await_selection(Instant::now() + EDIT_BUDGET, caret, || {
            let current = selection.replace(insertion.range);
            if current == caret {
                undo.selection_changed();
            }
            Some(current)
        });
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
            assert!(!insertion.remove_with(
                &undo,
                now + EDIT_BUDGET,
                || now,
                |read, _| match read {
                    Read::Focus => selection.get() == caret || !matches!(change, LostFocus),
                    Read::Selection(expected) => selection.get() == expected,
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
                                return Write::Failed;
                            }
                        }
                        Edit::Restore(range) => selection.set(range),
                        Edit::Delete if matches!(change, DeletionFailed) => return Write::Failed,
                        Edit::Delete => panic!("the original text is no longer verified"),
                    }
                    Write::Applied
                },
            ));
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
            let restore_by = deadline + EDIT_BUDGET;
            assert!(!insertion.remove_with(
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
                        Read::Selection(expected) => selection.get() == expected,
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
                    Write::Applied
                },
            ));
            assert_eq!(
                selection.get(),
                if expired { insertion.range } else { caret }
            );
        }
    }
}
