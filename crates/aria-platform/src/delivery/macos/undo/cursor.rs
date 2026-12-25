//! Undo in an xterm.js terminal, as VS Code's.
//!
//! It hides its text from Accessibility but keeps a hidden input on its
//! cursor. Backspace stops once the cursor is back where typing began.

use std::thread;
use std::time::{Duration, Instant};

use cidre::{arc, ax};
use unicode_width::UnicodeWidthChar;

use super::super::{DELETE_VIRTUAL_KEY, caret, insertable, observe, placement, post_key};
use super::{DictationUndo, Watch, in_front};
use crate::delivery::{Rect, UndoOutcome};

const READ_BUDGET: Duration = Duration::from_millis(200);
const MOVE_BUDGET: Duration = Duration::from_millis(900);
const POLL_INTERVAL: Duration = Duration::from_millis(15);
/// Equal reads in a row that show the cursor has stopped.
const STILL_READS: usize = 4;
/// The same, when the cursor isn't exactly where the keys should leave it,
/// so more of them may be on their way.
const SETTLED_READS: usize = 14;
/// Up to this many cells, a width half a point off still counts right.
const COUNTABLE_CELLS: f64 = 5.0;

pub(super) struct CursorInsertion {
    _watch: Watch,
    process: u32,
    field: arc::R<ax::UiElement>,
    track: Track,
    typed: usize,
}

impl CursorInsertion {
    pub(super) fn new(watch: Watch, process: u32, focus: &caret::Focus, cursor: Rect) -> Self {
        Self {
            _watch: watch,
            process,
            field: focus.element.retained(),
            track: Track::new(cursor),
            typed: 0,
        }
    }

    pub(super) fn field(&self) -> &ax::UiElement {
        &self.field
    }

    pub(super) fn has_text(&self) -> bool {
        self.typed > 0
    }

    pub(super) fn append(&mut self, text: &str) -> Result<(), &'static str> {
        if !text
            .chars()
            .all(|c| !c.is_control() && UnicodeWidthChar::width(c) == Some(1))
        {
            return Err("characters that don't take one cell each");
        }
        let count = text.chars().count();
        self.typed += count;
        self.track.longest_post = self.track.longest_post.max(count);
        Ok(())
    }

    pub(super) fn follow(&mut self, cursor: Rect) {
        self.track.typed_to(cursor);
    }

    pub(super) fn remove(self, undo: &DictationUndo) -> UndoOutcome {
        let holds_focus = caret::read_focus(self.process, Instant::now() + READ_BUDGET)
            .is_ok_and(|focus| focus.element.equal(&self.field));
        if insertable(observe()).ok() != Some(self.process) || !holds_focus {
            undo.refused("target not available at undo");
            return UndoOutcome::Refused;
        }
        Remover {
            undo,
            now: Instant::now,
            sleep: thread::sleep,
            in_front: || in_front(self.process),
            read: || placement::element_caret(&self.field, Instant::now() + READ_BUDGET),
            press: || post_key(DELETE_VIRTUAL_KEY).is_ok(),
        }
        .remove(self.track, self.typed)
    }
}

/// Where the cursor is against where typing began. `y` says nothing about the
/// row: the screen can scroll as a line wraps, and output above moves it.
#[derive(Debug, Clone, Copy)]
struct Track {
    start_x: f64,
    cursor: Rect,
    leftmost: f64,
    rightmost: f64,
    /// One read alone showed the cursor further left. A program can pass
    /// through there as it redraws.
    maybe_wrapped: Option<Wrap>,
    wraps: usize,
    longest_post: usize,
    rows_below: usize,
}

#[derive(Debug, Clone, Copy)]
struct Wrap {
    from: f64,
    to: f64,
}

impl Track {
    fn new(cursor: Rect) -> Self {
        Self {
            start_x: cursor.x,
            cursor,
            leftmost: cursor.x,
            rightmost: cursor.x,
            maybe_wrapped: None,
            wraps: 0,
            longest_post: 0,
            rows_below: 0,
        }
    }

    fn typed_to(&mut self, cursor: Rect) {
        match self.maybe_wrapped.take() {
            Some(wrap) if is_left_of(cursor.x, wrap.from) => {
                self.wraps += 1;
                self.leftmost = self.leftmost.min(wrap.to);
            }
            None if is_left_of(cursor.x, self.cursor.x) => {
                self.maybe_wrapped = Some(Wrap {
                    from: self.cursor.x,
                    to: cursor.x,
                });
                return;
            }
            Some(_) | None => {}
        }
        self.cursor = cursor;
        self.leftmost = self.leftmost.min(cursor.x);
        self.rightmost = self.rightmost.max(cursor.x);
    }

    /// Whether `typed` characters explain where the cursor stopped. Sets how
    /// many rows below the start that is.
    fn holds(&mut self, typed: usize) -> bool {
        if is_distance(self.cursor.x - self.start_x, typed, self.cursor.width) {
            self.rows_below = 0;
            return true;
        }
        let row = self.cells_past(self.leftmost, self.rightmost) + 1;
        let here = self.cells_past(self.leftmost, self.cursor.x);
        // The first row holds at least one of the characters.
        let Some(above) = typed.checked_sub(here + 1) else {
            return false;
        };
        self.rows_below = self.wraps.min(1 + above / row);
        // A longer post could wrap twice between two reads.
        self.rows_below > 0 && self.longest_post <= row
    }

    /// The width is rounded, so the cells may be wider than it says.
    fn cells_past(&self, from: f64, to: f64) -> usize {
        ((to - from) / (self.cursor.width + 0.5)) as usize
    }

    /// Meaningful only on the row typing began on.
    fn cells(&self) -> f64 {
        (self.cursor.x - self.start_x) / self.cursor.width
    }

    fn is_at_start(&self) -> bool {
        self.rows_below == 0 && self.cells().abs() < 0.5
    }

    /// Too small if the program dropped words.
    fn width_of(&self, typed: usize) -> f64 {
        if self.rows_below > 0 {
            return self.cursor.width;
        }
        (self.cursor.x - self.start_x) / typed as f64
    }

    /// Backspaces that can't pass the start. A lower row starts no further
    /// right than the leftmost cursor seen, so these stay on it. Only a single
    /// one may move up a row.
    fn safe_keys(&self) -> usize {
        if self.rows_below > 0 {
            return self.cells_past(self.leftmost, self.cursor.x).max(1);
        }
        let cells = self.cells();
        if cells <= COUNTABLE_CELLS {
            return cells.round() as usize;
        }
        self.cells_past(self.start_x, self.cursor.x)
    }
}

/// Past what rounding explains.
fn is_left_of(x: f64, other: f64) -> bool {
    x < other - 1.5
}

/// Accessibility rounds widths to whole points, so each cell may be off by
/// half of one.
fn is_distance(distance: f64, cells: usize, width: f64) -> bool {
    let cells = cells as f64;
    (distance - cells * width).abs() <= cells * 0.5 + 1.5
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
    R: FnMut() -> Option<Rect>,
    P: FnMut() -> bool,
{
    fn remove(&mut self, mut track: Track, typed: usize) -> UndoOutcome {
        if !self.await_typed(&mut track, typed) {
            return UndoOutcome::Refused;
        }
        if !self.undo.reserve_edit_while(&self.in_front) {
            self.undo.refused("interrupted before terminal deletion");
            return UndoOutcome::Refused;
        }
        let width = track.width_of(typed);
        let mut left = typed;
        while !track.is_at_start() {
            if left == 0 || (track.rows_below == 0 && track.cells() < 0.5) {
                self.undo
                    .refused("the cursor did not return to where typing began");
                return UndoOutcome::Unconfirmed;
            }
            let keys = track.safe_keys().min(left);
            for _ in 0..keys {
                // A key or click of the person's may have moved the cursor.
                if self.undo.is_interrupted(&self.in_front) || !(self.press)() {
                    self.undo.refused("interrupted during terminal deletion");
                    return UndoOutcome::Unconfirmed;
                }
            }
            left -= keys;
            if !self.await_deleted(&mut track, keys, width) {
                return UndoOutcome::Unconfirmed;
            }
        }
        if left > 0 {
            self.undo
                .refused("the cursor reached the start before every word was deleted");
            return UndoOutcome::Unconfirmed;
        }
        UndoOutcome::Removed
    }

    fn await_typed(&mut self, track: &mut Track, typed: usize) -> bool {
        self.await_cursor(
            "the cursor is not where the words would leave it",
            |cursor, still| {
                track.typed_to(cursor);
                still >= STILL_READS && track.holds(typed) && !track.is_at_start()
            },
        )
    }

    /// `width` only says how soon to trust the cursor. How far it is from the
    /// start still decides how many keys follow.
    fn await_deleted(&mut self, track: &mut Track, keys: usize, width: f64) -> bool {
        let from = track.cursor;
        self.await_cursor("backspace did not move the cursor back", |cursor, still| {
            let moved = Track { cursor, ..*track };
            // The keys can't pass the start, so none are left on their way.
            if moved.is_at_start() {
                *track = moved;
                return true;
            }
            // Keys still on their way would add to the next ones.
            let short = from.x - cursor.x - keys as f64 * width;
            let reads = if short.abs() > 1.5 {
                SETTLED_READS
            } else if keys == 1 {
                1
            } else {
                STILL_READS
            };
            if still < reads {
                return false;
            }
            *track = moved;
            if !is_distance(from.x - cursor.x, keys, cursor.width) {
                if track.rows_below == 0 || !is_left_of(from.x, cursor.x) {
                    track.cursor = from;
                    return false;
                }
                track.rows_below -= 1;
            }
            true
        })
    }

    fn await_cursor(
        &mut self,
        reason: &'static str,
        mut accept: impl FnMut(Rect, usize) -> bool,
    ) -> bool {
        let deadline = (self.now)() + MOVE_BUDGET;
        let mut last = None;
        let mut same = 0;
        loop {
            if self.undo.is_interrupted(&self.in_front) {
                self.undo.refused("interrupted during terminal check");
                return false;
            }
            let Some(cursor) = (self.read)() else {
                self.undo.refused("terminal cursor unreadable");
                return false;
            };
            same = if last == Some(cursor) { same + 1 } else { 1 };
            last = Some(cursor);
            if accept(cursor, same) {
                return true;
            }
            if (self.now)() >= deadline {
                self.undo.refused(reason);
                return false;
            }
            (self.sleep)(POLL_INTERVAL);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::delivery::macos::undo::tests::undo_taken;

    /// A line that wraps on the bottom row scrolls the screen, so its cursor
    /// stays on that row.
    struct Shell {
        line: String,
        columns: usize,
        width: f64,
        at_bottom: bool,
        scrolled: Cell<usize>,
        deletes: bool,
    }

    impl Shell {
        fn new(line: &str, columns: usize) -> Self {
            Self {
                line: line.to_owned(),
                columns,
                width: 7.0,
                at_bottom: false,
                scrolled: Cell::new(0),
                deletes: true,
            }
        }

        fn cursor(&self) -> Rect {
            let at = self.line.chars().count();
            let row = at / self.columns;
            if self.at_bottom {
                self.scrolled.set(self.scrolled.get().max(row));
            }
            Rect {
                x: (320.0 + (at % self.columns) as f64 * self.width).round(),
                y: 700.0 + (row as f64 - self.scrolled.get() as f64) * 14.0,
                width: self.width.round(),
                height: 14.0,
            }
        }
    }

    fn undo_in(
        shell: Shell,
        posts: &[&str],
        takes: impl Fn(&str) -> String,
        on_press: impl Fn(&DictationUndo),
    ) -> (UndoOutcome, String, Duration) {
        let undo = undo_taken();
        let mut shell = shell;
        let mut track = Track::new(shell.cursor());
        let mut typed = 0;
        for post in posts {
            track.typed_to(shell.cursor());
            shell.line.push_str(&takes(post));
            typed += post.chars().count();
            track.longest_post = track.longest_post.max(post.chars().count());
        }
        let shell = RefCell::new(shell);
        let began = Instant::now();
        let clock = Cell::new(began);
        let outcome = Remover {
            undo: &undo,
            now: || clock.get(),
            sleep: |time| clock.set(clock.get() + time),
            in_front: || true,
            read: || Some(shell.borrow().cursor()),
            press: || {
                on_press(&undo);
                let mut shell = shell.borrow_mut();
                if shell.deletes {
                    shell.line.pop();
                }
                true
            },
        }
        .remove(track, typed);
        (outcome, shell.into_inner().line, clock.get() - began)
    }

    const LONG: [&str; 5] = [
        "one two three",
        " four five six",
        " seven eight",
        " nine ten eleven",
        " twelve",
    ];

    #[test]
    fn exactly_the_typed_words_are_deleted() {
        let cases: [(usize, bool, f64, &[&str]); 4] = [
            (80, false, 7.0, &["hello", " there"]),
            // Cells of a zoomed window aren't whole points wide.
            (200, false, 7.4, &LONG),
            (30, false, 7.0, &LONG),
            (30, true, 8.6, &LONG),
        ];
        for (columns, at_bottom, width, posts) in cases {
            let shell = Shell {
                at_bottom,
                width,
                ..Shell::new("% keep: ", columns)
            };
            let (outcome, line, _) = undo_in(shell, posts, str::to_owned, |_| {});
            assert_eq!(
                (outcome, line.as_str()),
                (UndoOutcome::Removed, "% keep: "),
                "{columns} columns, bottom {at_bottom}, width {width}"
            );
        }
    }

    /// The status pill reports the undo only once the removal returns.
    #[test]
    fn a_line_in_cells_of_any_width_is_confirmed_at_once() {
        for width in [7.0, 7.4, 8.6] {
            let shell = Shell {
                width,
                ..Shell::new("% keep: ", 200)
            };
            let (outcome, _, took) = undo_in(shell, &LONG, str::to_owned, |_| {});
            assert_eq!(outcome, UndoOutcome::Removed);
            assert!(took <= Duration::from_millis(150), "{width}: {took:?}");
        }
    }

    #[test]
    fn earlier_text_survives_and_success_is_true_wherever_the_line_wraps() {
        let keeps: [fn(&str) -> String; 3] = [
            str::to_owned,
            |post| post.chars().take(post.len() / 2).collect(),
            |post| post.chars().skip(1).collect(),
        ];
        let mut undone = 0;
        for columns in 20..=100 {
            for start in 1..columns {
                for at_bottom in [false, true] {
                    for (dropping, takes) in keeps.iter().enumerate() {
                        let prompt = "p".repeat(start);
                        let shell = Shell {
                            at_bottom,
                            ..Shell::new(&prompt, columns)
                        };
                        let (outcome, line, _) = undo_in(shell, &LONG, takes, |_| {});
                        let at = format!("{columns} columns, start {start}, dropping {dropping}");
                        assert!(line.starts_with(&prompt), "{at}: {line}");
                        if outcome == UndoOutcome::Removed {
                            assert_eq!(line, prompt, "{at}");
                            undone += usize::from(dropping == 0);
                        }
                    }
                }
            }
        }
        let lines: usize = (20..=100).map(|columns| (columns - 1) * 2).sum();
        assert!(undone * 100 >= lines * 95, "undid {undone} of {lines}");
    }

    #[test]
    fn a_post_that_could_wrap_twice_unseen_is_refused_whole() {
        let words = "w".repeat(155);
        let (outcome, line, _) =
            undo_in(Shell::new("% keep: ", 80), &[&words], str::to_owned, |_| {});
        assert_eq!(outcome, UndoOutcome::Refused);
        assert_eq!(line, format!("% keep: {words}"));
    }

    #[test]
    fn a_redraw_or_a_line_printed_above_is_not_a_wrap() {
        let shell = Shell::new("% keep: ", 80);
        let start = shell.cursor();
        let mut track = Track::new(start);
        track.typed_to(Rect { x: 320.0, ..start });
        for typed in [2.0, 5.0] {
            track.typed_to(Rect {
                x: start.x + typed * 7.0,
                y: start.y + 14.0,
                ..start
            });
        }
        assert!(track.holds(5));
        assert_eq!(track.rows_below, 0);
        assert_eq!(track.safe_keys(), 5);
    }

    #[test]
    fn a_cursor_that_does_not_follow_the_words_refuses_the_undo() {
        let shell = Shell::new("% keep: ", 80);
        let (outcome, line, _) = undo_in(shell, &["hello"], |_| String::new(), |_| {});
        assert_eq!((outcome, line.as_str()), (UndoOutcome::Refused, "% keep: "));
    }

    #[test]
    fn keys_that_delete_nothing_and_a_persons_key_stop_the_deletion() {
        let shell = Shell {
            deletes: false,
            ..Shell::new("% keep: ", 80)
        };
        let (outcome, line, _) = undo_in(shell, &["hello"], str::to_owned, |_| {});
        assert_eq!(
            (outcome, line.as_str()),
            (UndoOutcome::Unconfirmed, "% keep: hello")
        );

        let presses = Cell::new(0);
        let shell = Shell::new("% keep: ", 80);
        let (outcome, line, _) = undo_in(shell, &["hello there"], str::to_owned, |undo| {
            presses.set(presses.get() + 1);
            if presses.get() == 3 {
                undo.discard();
            }
        });
        assert_eq!(
            (outcome, line.as_str()),
            (UndoOutcome::Unconfirmed, "% keep: hello th")
        );
    }
}
