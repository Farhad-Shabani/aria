//! Undo in a terminal known only by its screen text.
//!
//! Ghostty reports no caret, so the typed words are found by comparing the
//! screen with the one before them. One deleted letter must then leave the
//! screen before the rest are deleted, since Backspace only moves in Vim's
//! Normal mode.

use std::thread;
use std::time::{Duration, Instant};

use cidre::{arc, ax};

use super::super::paste::GhosttyTerminal;
use super::super::{DELETE_VIRTUAL_KEY, element, insertable, observe, post_key};
use super::terminal::{append_typed, probe_count};
use super::{DictationUndo, Watch, in_front};
use crate::delivery::UndoOutcome;

const READ_BUDGET: Duration = Duration::from_millis(200);
// Ghostty answers from a copy of its screen up to 500 ms old.
const SHOW_BUDGET: Duration = Duration::from_millis(900);
const SHOW_PER_KEY: Duration = Duration::from_millis(2);
const POLL_INTERVAL: Duration = Duration::from_millis(30);
const KEY_TIMEOUT: Duration = Duration::from_millis(150);
const MAX_ROWS: usize = 300;

pub(in crate::delivery::macos) enum Backspace {
    Posted,
    Ghostty(GhosttyTerminal),
}

impl Backspace {
    fn press(&self, process: u32) -> Result<(), &'static str> {
        match self {
            Self::Posted => post_key(DELETE_VIRTUAL_KEY).map_err(|_| "backspace not posted"),
            Self::Ghostty(terminal) => terminal.press_backspace(process, KEY_TIMEOUT),
        }
    }
}

pub(super) struct ScreenInsertion {
    _watch: Watch,
    process: u32,
    field: arc::R<ax::UiElement>,
    backspace: Backspace,
    before: Vec<String>,
    text: String,
}

impl ScreenInsertion {
    pub(super) fn capture(
        watch: Watch,
        process: u32,
        backspace: Backspace,
    ) -> Result<Self, &'static str> {
        let deadline = Instant::now() + READ_BUDGET;
        let pid = i32::try_from(process).map_err(|_| "process id out of range")?;
        let field = element::focused_element(&ax::UiElement::with_app_pid(pid), deadline)?;
        let before = rows_of(&element::text(&field, deadline)?);
        Ok(Self {
            _watch: watch,
            process,
            field,
            backspace,
            before,
            text: String::new(),
        })
    }

    pub(super) fn field(&self) -> &ax::UiElement {
        &self.field
    }

    pub(super) fn has_text(&self) -> bool {
        !self.text.is_empty()
    }

    pub(super) fn append(&mut self, text: &str) -> Result<(), &'static str> {
        append_typed(&mut self.text, text)
    }

    pub(super) fn remove(&self, undo: &DictationUndo) -> UndoOutcome {
        let holds_focus = || {
            let deadline = Instant::now() + READ_BUDGET;
            i32::try_from(self.process).is_ok_and(|pid| {
                element::focused_element(&ax::UiElement::with_app_pid(pid), deadline)
                    .is_ok_and(|focused| self.field.equal(&focused))
            })
        };
        if insertable(observe()).ok() != Some(self.process) || !holds_focus() {
            undo.refused("target not available at undo");
            return UndoOutcome::Refused;
        }
        Remover {
            undo,
            now: Instant::now,
            sleep: thread::sleep,
            in_front: || in_front(self.process),
            read: || {
                element::text(&self.field, Instant::now() + READ_BUDGET).map(|text| rows_of(&text))
            },
            press: || self.backspace.press(self.process),
        }
        .remove(&self.before, &self.text)
    }
}

struct Remover<'a, N, S, F, R, P> {
    undo: &'a DictationUndo,
    now: N,
    sleep: S,
    in_front: F,
    read: R,
    press: P,
}

impl<N, S, F, R, P> Remover<'_, N, S, F, R, P>
where
    N: Fn() -> Instant,
    S: Fn(Duration),
    F: Fn() -> bool,
    R: FnMut() -> Result<Vec<String>, &'static str>,
    P: FnMut() -> Result<(), &'static str>,
{
    fn remove(&mut self, before: &[String], text: &str) -> UndoOutcome {
        let probe = match probe_count(text) {
            Ok(probe) => probe,
            Err(reason) => {
                self.undo.refused(reason);
                return UndoOutcome::Refused;
            }
        };
        let Some((place, shown, typed)) = self.await_rows(SHOW_BUDGET, |rows| {
            let place = locate(before, rows, text)?;
            let shown = count(rows, &place.original);
            let typed = starting(rows, &place.prefix, text);
            Ok((place, shown, typed))
        }) else {
            return UndoOutcome::Refused;
        };
        if !self.undo.reserve_edit_while(&self.in_front) {
            self.undo.refused("interrupted before terminal deletion");
            return UndoOutcome::Refused;
        }

        let restored = |rows: &[String]| {
            (count(rows, &place.original) > shown)
                .then_some(())
                .ok_or("the line did not return to its earlier text")
        };
        let total = text.chars().count();
        let left: String = text.chars().take(total - probe).collect();
        // A shell can suggest other words after the ones left. The same letter
        // suggested again looks as if nothing was deleted.
        let is_suggested = |rows: &[String]| {
            place.after.is_empty()
                && starting(rows, &place.prefix, text) < typed
                && starting(rows, &place.prefix, &left) >= typed
        };
        if self.press_times(probe).is_err() {
            return UndoOutcome::Unconfirmed;
        }
        let deleted = self.await_rows(SHOW_BUDGET, |rows| {
            if left.trim().is_empty() {
                return restored(rows);
            }
            let is_gone =
                locate(before, rows, &left).is_ok_and(|now| now == place) || is_suggested(rows);
            is_gone
                .then_some(())
                .ok_or("backspace did not delete the last letter")
        });
        if deleted.is_none() {
            return UndoOutcome::Unconfirmed;
        }

        let rest = total - probe;
        if rest == 0 {
            return UndoOutcome::Removed;
        }
        if self.press_times(rest).is_err() {
            return UndoOutcome::Unconfirmed;
        }
        let budget = SHOW_BUDGET
            + SHOW_PER_KEY.saturating_mul(u32::try_from(rest).unwrap_or(u32::MAX).min(1000));
        match self.await_rows(budget, restored) {
            Some(()) => UndoOutcome::Removed,
            None => UndoOutcome::Unconfirmed,
        }
    }

    fn press_times(&mut self, count: usize) -> Result<(), ()> {
        for _ in 0..count {
            // A key or click of the person's may have moved the caret.
            if self.undo.is_interrupted(&self.in_front) {
                self.undo.refused("interrupted during terminal deletion");
                return Err(());
            }
            (self.press)().map_err(|reason| {
                self.undo.refused(reason);
            })?;
        }
        Ok(())
    }

    fn await_rows<T>(
        &mut self,
        budget: Duration,
        judge: impl Fn(&[String]) -> Result<T, &'static str>,
    ) -> Option<T> {
        let deadline = (self.now)() + budget;
        loop {
            if self.undo.is_interrupted(&self.in_front) {
                self.undo.refused("interrupted during terminal check");
                return None;
            }
            let reason = match (self.read)().and_then(|rows| judge(&rows)) {
                Ok(value) => return Some(value),
                Err(reason) => reason,
            };
            if (self.now)() >= deadline {
                self.undo.refused(reason);
                return None;
            }
            (self.sleep)(POLL_INTERVAL);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    prefix: String,
    after: String,
    original: String,
}

/// Finds `text` in a line that changed since `before`, and names the line it
/// went into. Refuses when two different places fit.
fn locate(before: &[String], now: &[String], text: &str) -> Result<Place, &'static str> {
    let mut found: Option<Place> = None;
    for (index, row) in now.iter().enumerate() {
        if count(now, row) <= count(before, row) {
            continue;
        }
        for (start, _) in row.char_indices() {
            let Some(after) = ends_after(&now[index..], start, text) else {
                continue;
            };
            let prefix = &row[..start];
            let Some(original) = original_of(before, now, prefix, &after) else {
                continue;
            };
            let place = Place {
                prefix: prefix.to_owned(),
                after,
                original,
            };
            match &found {
                Some(other) if *other != place => return Err("the words fit more than one place"),
                _ => found = Some(place),
            }
        }
    }
    found.ok_or("the words are not on the screen as typed")
}

/// What follows `text` when it starts at `start` of the first row. An app may
/// wrap it at a space and indent the rows below, but no further than `start`.
fn ends_after(rows: &[String], start: usize, text: &str) -> Option<String> {
    let (text, spaces) = text.split_at(text.trim_end_matches(' ').len());
    // Rows are kept without their trailing spaces. Before other text, a space
    // the program dropped would make one Backspace too many.
    let after_spaces = |rest: &str| {
        let after = rest.trim();
        (after.is_empty() || rest.starts_with(spaces)).then(|| after.to_owned())
    };
    let (first, below) = rows.split_first()?;
    let shown = &first[start..];
    if let Some(rest) = shown.strip_prefix(text) {
        return after_spaces(rest);
    }
    let mut left = text.strip_prefix(shown).filter(|_| !shown.is_empty())?;
    let widest = first[..start].chars().count();
    let mut indent = None;
    for row in below {
        let content = row.trim_start_matches(' ');
        let margin = row.len() - content.len();
        if content.is_empty() || margin > widest || *indent.get_or_insert(margin) != margin {
            return None;
        }
        left = left.strip_prefix(' ').unwrap_or(left);
        if let Some(rest) = content.strip_prefix(left) {
            return after_spaces(rest);
        }
        left = left.strip_prefix(content)?;
    }
    None
}

/// The line that `prefix` and `after` came from, which must have left the
/// screen. With nothing after the words, it may have ended in a prompt's
/// placeholder.
fn original_of(before: &[String], now: &[String], prefix: &str, after: &str) -> Option<String> {
    let mut placeholder = None;
    for row in before {
        if count(before, row) <= count(now, row) {
            continue;
        }
        let Some(tail) = after_prefix(row, prefix) else {
            continue;
        };
        if tail.trim() == after {
            return Some(row.clone());
        }
        if after.is_empty() {
            if placeholder.as_ref().is_some_and(|other| other != row) {
                return None;
            }
            placeholder = Some(row.clone());
        }
    }
    placeholder
}

fn after_prefix<'a>(row: &'a str, prefix: &str) -> Option<&'a str> {
    row.strip_prefix(prefix).or_else(|| {
        // Rows are kept without their trailing spaces.
        let spaces = prefix.strip_prefix(row)?;
        spaces.chars().all(|c| c == ' ').then_some("")
    })
}

fn count(rows: &[String], row: &str) -> usize {
    rows.iter().filter(|other| *other == row).count()
}

fn starting(rows: &[String], prefix: &str, text: &str) -> usize {
    let text = text.trim_end_matches(' ');
    rows.iter()
        .filter(|row| {
            row.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(text))
        })
        .count()
}

fn rows_of(text: &str) -> Vec<String> {
    let mut rows: Vec<String> = text
        .trim_end()
        .rsplit('\n')
        .take(MAX_ROWS)
        .map(|row| row.trim_end().to_owned())
        .collect();
    rows.reverse();
    rows
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::delivery::macos::undo::tests::undo_taken;

    #[test]
    fn words_are_found_in_the_line_they_went_into() {
        let cases = [
            (
                "git status now",
                "% ls\na b\n%",
                "% ls\na b\n% git status now",
                "% ",
                "",
            ),
            // The same words ran earlier.
            ("go on", "% go on\n%", "% go on\n% go on", "% ", ""),
            // Typed into the middle of a draft.
            (
                "the report ",
                "> send today",
                "> send the report today",
                "> send ",
                "today",
            ),
            // A prompt's placeholder leaves as words arrive.
            ("hello there", "> Try \"fix it\"", "> hello there", "> ", ""),
            // An app wraps at a space and indents the next row.
            (
                "one two three four five",
                "* 1s\n>\n---",
                "* 2s\n> one two three\n  four five\n---",
                "> ",
                "",
            ),
        ];
        for (text, before, now, prefix, after) in cases {
            let place = locate(&rows_of(before), &rows_of(now), text).expect(text);
            assert_eq!(
                (place.prefix.as_str(), place.after.as_str()),
                (prefix, after)
            );
        }
    }

    #[test]
    fn words_that_are_changed_missing_or_in_two_places_are_not_found() {
        let cases = [
            ("%", "% [Pasted text #1]", "hello"),
            ("%", "% hallo", "hello"),
            ("% hello\n%", "% hello\n% x", "hello"),
            ("a\nb", "a hello\nb hello", " hello"),
            // The program dropped the last space before the person's text.
            ("> send today", "> send plan btoday", "plan b "),
        ];
        for (before, now, text) in cases {
            assert!(
                locate(&rows_of(before), &rows_of(now), text).is_err(),
                "{now:?} matched"
            );
        }
    }

    fn undo_in(
        draft: &str,
        text: &str,
        press: impl Fn(&mut String, &DictationUndo),
    ) -> (UndoOutcome, String) {
        let undo = undo_taken();
        let line = RefCell::new(format!("{draft}{text}"));
        let clock = RefCell::new(Instant::now());
        let outcome = Remover {
            undo: &undo,
            now: || *clock.borrow(),
            sleep: |time| *clock.borrow_mut() += time,
            in_front: || true,
            read: || Ok(rows_of(&format!("% old\n% {}", line.borrow()))),
            press: || {
                press(&mut line.borrow_mut(), &undo);
                Ok(())
            },
        }
        .remove(&rows_of(&format!("% old\n% {draft}")), text);
        (outcome, line.into_inner())
    }

    #[test]
    fn exactly_the_typed_words_are_deleted() {
        for (draft, text) in [("", "hello there"), ("keep", " this one "), ("", "é")] {
            let (outcome, line) = undo_in(draft, text, |line, _| {
                line.pop();
            });
            assert_eq!((outcome, line.as_str()), (UndoOutcome::Removed, draft));
        }
    }

    #[test]
    fn a_shell_suggestion_does_not_hide_the_deleted_letter() {
        let undo = undo_taken();
        let line = RefCell::new("git stab".to_owned());
        let clock = RefCell::new(Instant::now());
        let outcome = Remover {
            undo: &undo,
            now: || *clock.borrow(),
            sleep: |time| *clock.borrow_mut() += time,
            in_front: || true,
            read: || {
                let line = line.borrow();
                let suggested = if *line == "git sta" { "sh" } else { "" };
                Ok(rows_of(&format!("% old\n% {line}{suggested}")))
            },
            press: || {
                line.borrow_mut().pop();
                Ok(())
            },
        }
        .remove(&rows_of("% old\n%"), "git stab");

        assert_eq!(outcome, UndoOutcome::Removed);
        assert_eq!(line.into_inner(), "");
    }

    #[test]
    fn a_backspace_that_deletes_nothing_stops_the_undo() {
        let presses = RefCell::new(0);
        let (outcome, line) = undo_in("keep ", "hello", |_, _| *presses.borrow_mut() += 1);

        assert_eq!(outcome, UndoOutcome::Unconfirmed);
        assert_eq!(line, "keep hello");
        assert_eq!(presses.into_inner(), 1);
    }

    #[test]
    fn a_key_from_the_person_stops_the_deletion() {
        let presses = RefCell::new(0);
        let (outcome, line) = undo_in("keep ", "hello there", |line, undo| {
            line.pop();
            *presses.borrow_mut() += 1;
            if *presses.borrow() == 3 {
                undo.discard();
            }
        });

        assert_eq!(outcome, UndoOutcome::Unconfirmed);
        assert_eq!(line, "keep hello th");
    }
}
