use std::thread;
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use cidre::{arc, ax};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::super::paste::{BackspaceError, TmuxPane};
use super::super::{element, insertable, observe};
use super::{DictationUndo, Watch, in_front};
use crate::delivery::{MAX_TEXT_BYTES, UndoOutcome};

pub(super) const INITIAL_CAPTURE_BUDGET: Duration = Duration::from_millis(200);
const SETTLE_BUDGET: Duration = Duration::from_millis(250);
const PROBE_BUDGET: Duration = Duration::from_millis(250);
const CONFIRM_BASE_BUDGET: Duration = Duration::from_millis(400);
const CONFIRM_MAX_BUDGET: Duration = Duration::from_millis(1000);
const POLL_INTERVAL: Duration = Duration::from_millis(15);
const TMUX_CALL_TIMEOUT: Duration = Duration::from_millis(150);
const MAX_TRAILING_SPACES_FOR_PROBE: usize = 4;

const GUARD_FIELDS: &str = "#{pid}|#{session_id}|#{window_id}|#{pane_id}|#{pane_active}|#{window_active}|\
 #{pane_in_mode}|#{pane_input_off}|#{pane_dead}|#{pane_synchronized}|\
 #{session_attached}|#{cursor_flag}|#{alternate_on}|#{pane_width}|#{pane_height}|\
 #{cursor_x}|#{cursor_y}|#{pane_pid}";

fn capture_format() -> String {
    format!("{GUARD_FIELDS}|#{{pane_current_command}}")
}

pub(super) struct TmuxInsertion {
    _watch: Watch,
    process: u32,
    field: Option<arc::R<ax::UiElement>>,
    pane: TmuxPane,
    initial: InitialAnchor,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitialAnchor {
    server: i32,
    session_id: String,
    window_id: String,
    pane_id: String,
    pane_pid: u32,
    command: String,
    alternate_on: bool,
    width: usize,
    height: usize,
    cursor_x: usize,
    prefix: String,
    after: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneSnapshot {
    server: i32,
    session_id: String,
    window_id: String,
    pane_id: String,
    pane_active: bool,
    window_active: bool,
    in_mode: bool,
    input_off: bool,
    dead: bool,
    synchronized: bool,
    session_attached: usize,
    cursor_visible: bool,
    alternate_on: bool,
    width: usize,
    height: usize,
    cursor_x: usize,
    cursor_y: usize,
    pane_pid: u32,
    command: String,
    rows: Vec<String>,
}

enum Poll<T> {
    Ready(T),
    Retry(&'static str),
    Fatal(&'static str),
}

struct Remover<'a, N, S, F, C, B> {
    undo: &'a DictationUndo,
    now: N,
    sleep: S,
    in_front: F,
    capture: C,
    send_backspaces: B,
}

impl TmuxInsertion {
    pub(super) fn capture_initial(
        watch: Watch,
        process: u32,
        pane: &TmuxPane,
        deadline: Instant,
        cancel: &CancelToken,
    ) -> Result<Self, &'static str> {
        let field = i32::try_from(process).ok().and_then(|pid| {
            element::focused_element(&ax::UiElement::with_app_pid(pid), deadline).ok()
        });
        let remaining = || {
            deadline
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or("tmux capture deadline expired")
        };
        let format = capture_format();
        let header_raw = pane.capture_header(&format, remaining()?, cancel)?;
        let header = PaneSnapshot::parse_header(&header_raw)?;
        check_initial_header(&header, pane.server(), pane.pane_id())?;
        let line_raw = pane.capture_line(&format, header.cursor_y, remaining()?, cancel)?;
        let snapshot = PaneSnapshot::parse_line(&line_raw)?;
        let initial = InitialAnchor::from_cursor_line(
            &snapshot,
            pane.server(),
            pane.pane_id(),
            header.cursor_y,
        )?;
        Ok(Self {
            _watch: watch,
            process,
            field,
            pane: pane.clone(),
            initial,
            text: String::new(),
        })
    }

    pub(super) fn field(&self) -> Option<arc::R<ax::UiElement>> {
        self.field.as_ref().map(|field| field.retained())
    }

    pub(super) fn matches_field(&self, element: &ax::UiElement) -> bool {
        self.field
            .as_ref()
            .is_some_and(|field| field.equal(element))
    }

    pub(super) fn has_text(&self) -> bool {
        !self.text.is_empty()
    }

    pub(super) fn append(&mut self, text: &str) -> Result<(), &'static str> {
        if text.len() > MAX_TEXT_BYTES - self.text.len() {
            return Err("insertion too large");
        }
        if !text.chars().all(|ch| {
            !ch.is_control() && UnicodeWidthChar::width(ch).is_some_and(|w| w == 1 || w == 2)
        }) {
            return Err("non-undoable terminal characters");
        }
        self.text.push_str(text);
        Ok(())
    }

    pub(super) fn remove(&self, undo: &DictationUndo) -> UndoOutcome {
        if insertable(observe()).ok() != Some(self.process) {
            undo.refused("target not available at undo");
            return UndoOutcome::Refused;
        }
        let cancel = undo.cancel();
        if self.pane.check_pin_with_cancel(cancel).is_err() {
            undo.refused("tmux pane no longer focused at undo");
            return UndoOutcome::Refused;
        }
        let format = capture_format();
        let mut remover = Remover {
            undo,
            now: Instant::now,
            sleep: thread::sleep,
            in_front: || in_front(self.process),
            capture: |timeout| {
                let raw = self.pane.capture(&format, timeout, cancel)?;
                PaneSnapshot::parse(&raw)
            },
            send_backspaces: |guard: &str, count, timeout| {
                if !in_front(self.process) {
                    return Err(BackspaceError::Refused("focus lost before tmux backspace"));
                }
                if self.pane.check_pin_with_cancel(cancel).is_err() {
                    return Err(BackspaceError::Refused(
                        "tmux pane no longer focused before backspace",
                    ));
                }
                self.pane.send_backspaces(guard, count, timeout, cancel)
            },
        };
        remover.remove(&self.initial, &self.text)
    }
}

impl<N, S, F, C, B> Remover<'_, N, S, F, C, B>
where
    N: Fn() -> Instant,
    S: Fn(Duration),
    F: Fn() -> bool,
    C: FnMut(Duration) -> Result<PaneSnapshot, &'static str>,
    B: FnMut(&str, usize, Duration) -> Result<(), BackspaceError>,
{
    fn remove(&mut self, initial: &InitialAnchor, text: &str) -> UndoOutcome {
        let Some(probe) = probe_count(text) else {
            self.undo.refused("insertion cannot be probed safely");
            return UndoOutcome::Refused;
        };
        if !UnicodeSegmentation::graphemes(text, true).all(|g| g.chars().count() == 1) {
            self.undo
                .refused("multi-scalar grapheme in terminal insertion");
            return UndoOutcome::Refused;
        }
        let total = text.chars().count();
        let after_probe_text = text
            .char_indices()
            .rev()
            .nth(probe - 1)
            .map_or("", |(idx, _)| &text[..idx]);

        let settle_deadline = (self.now)() + SETTLE_BUDGET;
        let Some((pre_snapshot, probe_after)) = self.poll_until(settle_deadline, |snapshot| {
            if let Err(reason) = initial.check_stable(snapshot) {
                return Poll::Fatal(reason);
            }
            match match_insertion(snapshot, initial, text) {
                Ok(after) => Poll::Ready((snapshot.clone(), after.to_owned())),
                Err(reason) => Poll::Retry(reason),
            }
        }) else {
            return UndoOutcome::Refused;
        };

        if self.undo.is_discarded()
            || !(self.in_front)()
            || !self.undo.reserve_edit()
            || self.undo.is_discarded()
            || !(self.in_front)()
        {
            self.undo.refused("interrupted before tmux deletion");
            return UndoOutcome::Refused;
        }

        let probe_guard = initial.backspace_guard(pre_snapshot.cursor_x, pre_snapshot.cursor_y);
        if let Err(error) = (self.send_backspaces)(&probe_guard, probe, TMUX_CALL_TIMEOUT) {
            self.undo.refused(error.reason());
            return match error {
                BackspaceError::Refused(_) => UndoOutcome::Refused,
                BackspaceError::Unconfirmed(_) => UndoOutcome::Unconfirmed,
            };
        }

        let probe_deadline = (self.now)() + PROBE_BUDGET;
        let Some(post_probe) = self.poll_until(probe_deadline, |snapshot| {
            if let Err(reason) = initial.check_stable(snapshot) {
                return Poll::Fatal(reason);
            }
            if snapshot.cursor_x == pre_snapshot.cursor_x
                && snapshot.cursor_y == pre_snapshot.cursor_y
                && snapshot.rows == pre_snapshot.rows
            {
                return Poll::Retry("tmux screen did not update after probe");
            }
            let Ok(after) = match_insertion(snapshot, initial, after_probe_text) else {
                return Poll::Retry("tmux screen did not match after probe");
            };
            let after_ok = if after_probe_text.is_empty() {
                restored_after_matches(after, &probe_after, &initial.after)
            } else {
                probe_after_matches(after, &probe_after, &initial.after)
            };
            if after_ok {
                Poll::Ready(snapshot.clone())
            } else {
                Poll::Retry("terminal probe did not delete text")
            }
        }) else {
            return UndoOutcome::Unconfirmed;
        };

        let remaining = total - probe;
        if remaining == 0 {
            return UndoOutcome::Removed;
        }

        if self.undo.is_discarded() || !(self.in_front)() {
            self.undo.refused("interrupted after tmux probe");
            return UndoOutcome::Unconfirmed;
        }

        let bulk_guard = initial.backspace_guard(post_probe.cursor_x, post_probe.cursor_y);
        if let Err(error) = (self.send_backspaces)(&bulk_guard, remaining, TMUX_CALL_TIMEOUT) {
            self.undo.refused(error.reason());
            return UndoOutcome::Unconfirmed;
        }

        let confirm_budget = CONFIRM_BASE_BUDGET
            .saturating_add(Duration::from_millis((remaining as u64).saturating_mul(2)))
            .min(CONFIRM_MAX_BUDGET);
        let confirm_deadline = (self.now)() + confirm_budget;
        let confirmed = self.poll_until(confirm_deadline, |snapshot| {
            if let Err(reason) = initial.check_stable(snapshot) {
                return Poll::Fatal(reason);
            }
            match match_insertion(snapshot, initial, "") {
                Ok(after) if restored_after_matches(after, &probe_after, &initial.after) => {
                    Poll::Ready(())
                }
                Ok(_) => Poll::Retry("tmux trailing text did not match after deletion"),
                Err(reason) => Poll::Retry(reason),
            }
        });
        match confirmed {
            Some(()) => UndoOutcome::Removed,
            None => UndoOutcome::Unconfirmed,
        }
    }

    fn poll_until<T>(
        &mut self,
        deadline: Instant,
        mut judge: impl FnMut(&PaneSnapshot) -> Poll<T>,
    ) -> Option<T> {
        let mut last_reason = "tmux screen did not match expected text";
        loop {
            if self.undo.is_discarded() {
                self.undo.refused("interrupted during tmux verification");
                return None;
            }
            if !(self.in_front)() {
                self.undo.refused("focus lost during tmux verification");
                return None;
            }
            let Some(left) = deadline
                .checked_duration_since((self.now)())
                .filter(|d| !d.is_zero())
            else {
                self.undo.refused(last_reason);
                return None;
            };
            let snapshot = match (self.capture)(left.min(TMUX_CALL_TIMEOUT)) {
                Ok(snapshot) => snapshot,
                Err(reason) => {
                    self.undo.refused(reason);
                    return None;
                }
            };
            match judge(&snapshot) {
                Poll::Ready(value) => return Some(value),
                Poll::Retry(reason) => last_reason = reason,
                Poll::Fatal(reason) => {
                    self.undo.refused(reason);
                    return None;
                }
            }
            let Some(remaining) = deadline
                .checked_duration_since((self.now)())
                .filter(|d| !d.is_zero())
            else {
                self.undo.refused(last_reason);
                return None;
            };
            (self.sleep)(remaining.min(POLL_INTERVAL));
        }
    }
}

impl InitialAnchor {
    fn from_cursor_line(
        snapshot: &PaneSnapshot,
        expected_server: i32,
        expected_pane: &str,
        captured_y: usize,
    ) -> Result<Self, &'static str> {
        check_initial_header(snapshot, expected_server, expected_pane)?;
        if snapshot.cursor_y != captured_y {
            return Err("tmux cursor moved during initial capture");
        }
        let row = snapshot.rows.first().ok_or("tmux cursor row missing")?;
        Self::from_row(snapshot, row)
    }

    #[cfg(test)]
    fn from_snapshot(
        snapshot: &PaneSnapshot,
        expected_server: i32,
        expected_pane: &str,
    ) -> Result<Self, &'static str> {
        check_initial_header(snapshot, expected_server, expected_pane)?;
        let row = snapshot
            .rows
            .get(snapshot.cursor_y)
            .ok_or("tmux cursor row out of bounds")?;
        Self::from_row(snapshot, row)
    }

    fn from_row(snapshot: &PaneSnapshot, row: &str) -> Result<Self, &'static str> {
        let (before, after) = slice_at_col(row, snapshot.cursor_x)
            .ok_or("tmux cursor column does not align with characters")?;
        Ok(Self {
            server: snapshot.server,
            session_id: snapshot.session_id.clone(),
            window_id: snapshot.window_id.clone(),
            pane_id: snapshot.pane_id.clone(),
            pane_pid: snapshot.pane_pid,
            command: snapshot.command.clone(),
            alternate_on: snapshot.alternate_on,
            width: snapshot.width,
            height: snapshot.height,
            cursor_x: snapshot.cursor_x,
            prefix: before.to_owned(),
            after: after.trim_end_matches(' ').to_owned(),
        })
    }

    fn check_stable(&self, snapshot: &PaneSnapshot) -> Result<(), &'static str> {
        if snapshot.server != self.server {
            return Err("tmux server changed");
        }
        if snapshot.session_id != self.session_id
            || snapshot.window_id != self.window_id
            || snapshot.pane_id != self.pane_id
            || snapshot.pane_pid != self.pane_pid
        {
            return Err("tmux pane changed");
        }
        check_eligible(snapshot)?;
        if snapshot.alternate_on != self.alternate_on {
            return Err("tmux alternate screen changed");
        }
        if snapshot.width != self.width || snapshot.height != self.height {
            return Err("tmux pane resized");
        }
        if snapshot.command != self.command {
            return Err("tmux foreground program changed");
        }
        Ok(())
    }

    fn backspace_guard(&self, cursor_x: usize, cursor_y: usize) -> String {
        format!(
            "#{{==:{GUARD_FIELDS},{}|{}|{}|{}|1|1|0|0|0|0|1|1|{}|{}|{}|{}|{}|{}}}",
            self.server,
            self.session_id,
            self.window_id,
            self.pane_id,
            u8::from(self.alternate_on),
            self.width,
            self.height,
            cursor_x,
            cursor_y,
            self.pane_pid,
        )
    }
}

fn check_initial_header(
    snapshot: &PaneSnapshot,
    expected_server: i32,
    expected_pane: &str,
) -> Result<(), &'static str> {
    if snapshot.server != expected_server {
        return Err("tmux server mismatch");
    }
    if snapshot.pane_id != expected_pane {
        return Err("tmux pane mismatch");
    }
    check_eligible(snapshot)
}

fn check_eligible(snapshot: &PaneSnapshot) -> Result<(), &'static str> {
    if !snapshot.pane_active || !snapshot.window_active {
        return Err("tmux pane inactive");
    }
    if snapshot.in_mode {
        return Err("tmux pane in mode");
    }
    if snapshot.input_off {
        return Err("tmux pane input disabled");
    }
    if snapshot.dead {
        return Err("tmux pane dead");
    }
    if snapshot.synchronized {
        return Err("tmux pane synchronized");
    }
    if snapshot.session_attached != 1 {
        return Err("multiple tmux clients attached");
    }
    if !snapshot.cursor_visible {
        return Err("tmux cursor hidden");
    }
    Ok(())
}

impl PaneSnapshot {
    fn parse(output: &str) -> Result<Self, &'static str> {
        Self::parse_rows(output, None)
    }

    fn parse_header(output: &str) -> Result<Self, &'static str> {
        Self::parse_rows(output, Some(0))
    }

    fn parse_line(output: &str) -> Result<Self, &'static str> {
        Self::parse_rows(output, Some(1))
    }

    fn parse_rows(output: &str, expected_rows: Option<usize>) -> Result<Self, &'static str> {
        let mut lines = output.lines();
        let header = lines.next().ok_or("tmux capture returned no header")?;
        let mut fields = header.splitn(19, '|');
        fn next<'a>(fields: &mut std::str::SplitN<'a, char>) -> Result<&'a str, &'static str> {
            fields.next().ok_or("tmux header missing field")
        }
        let server: i32 = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux server pid")?;
        let session_id = validated_tmux_id(next(&mut fields)?, '$')?;
        let window_id = validated_tmux_id(next(&mut fields)?, '@')?;
        let pane_id = validated_tmux_id(next(&mut fields)?, '%')?;
        let pane_active = parse_flag(next(&mut fields)?)?;
        let window_active = parse_flag(next(&mut fields)?)?;
        let in_mode = parse_flag(next(&mut fields)?)?;
        let input_off = parse_flag(next(&mut fields)?)?;
        let dead = parse_flag(next(&mut fields)?)?;
        let synchronized = parse_flag(next(&mut fields)?)?;
        let session_attached: usize = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux session_attached")?;
        let cursor_visible = parse_flag(next(&mut fields)?)?;
        let alternate_on = parse_flag(next(&mut fields)?)?;
        let width: usize = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux pane_width")?;
        let height: usize = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux pane_height")?;
        let cursor_x: usize = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux cursor_x")?;
        let cursor_y: usize = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux cursor_y")?;
        let pane_pid: u32 = next(&mut fields)?
            .parse()
            .map_err(|_| "invalid tmux pane_pid")?;
        let command = next(&mut fields)?.to_owned();

        if width == 0 || height == 0 || cursor_y >= height || cursor_x > width {
            return Err("tmux cursor outside pane bounds");
        }
        let rows: Vec<String> = lines.map(str::to_owned).collect();
        let expected = expected_rows.unwrap_or(height);
        if rows.len() != expected {
            return Err("tmux capture row count mismatch");
        }
        Ok(Self {
            server,
            session_id,
            window_id,
            pane_id,
            pane_active,
            window_active,
            in_mode,
            input_off,
            dead,
            synchronized,
            session_attached,
            cursor_visible,
            alternate_on,
            width,
            height,
            cursor_x,
            cursor_y,
            pane_pid,
            command,
            rows,
        })
    }
}

fn validated_tmux_id(value: &str, prefix: char) -> Result<String, &'static str> {
    let digits = value
        .strip_prefix(prefix)
        .ok_or("invalid tmux identifier prefix")?;
    if digits.is_empty() || digits.len() > 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid tmux identifier");
    }
    Ok(value.to_owned())
}

fn parse_flag(value: &str) -> Result<bool, &'static str> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err("invalid tmux boolean flag"),
    }
}

// Cross trailing spaces plus the last non-space char so Vim Normal mode
// (which moves left without deleting) leaves a visible char after the cursor.
fn probe_count(text: &str) -> Option<usize> {
    let total = text.chars().count();
    if total == 0 {
        return None;
    }
    let trailing_spaces = text.chars().rev().take_while(|&c| c == ' ').count();
    if trailing_spaces >= total || trailing_spaces > MAX_TRAILING_SPACES_FOR_PROBE {
        return None;
    }
    Some(trailing_spaces + 1)
}

fn probe_after_matches(actual: &str, probe_after: &str, initial_after: &str) -> bool {
    if actual == probe_after {
        return true;
    }
    // Wrapped mid-draft suffix can pull back onto the cursor row as characters
    // delete, extending `probe_after` toward `initial_after`.
    !probe_after.is_empty() && actual.starts_with(probe_after) && initial_after.starts_with(actual)
}

fn restored_after_matches(actual: &str, probe_after: &str, initial_after: &str) -> bool {
    if !probe_after.is_empty() {
        actual == probe_after || (!initial_after.is_empty() && actual == initial_after)
    } else {
        actual.is_empty() || actual == initial_after
    }
}

// Wait for the next positive-width cell so trailing combining marks stay
// with the character before the cursor.
fn slice_at_col(row: &str, target_col: usize) -> Option<(&str, &str)> {
    if target_col == 0 {
        return Some(("", row));
    }
    let mut col = 0usize;
    for (byte_idx, ch) in row.char_indices() {
        let width = UnicodeWidthChar::width(ch)?;
        if col == target_col && width > 0 {
            return Some(row.split_at(byte_idx));
        }
        col = col.checked_add(width)?;
        if col > target_col {
            return None;
        }
    }
    (col == target_col).then_some((row, ""))
}

fn match_insertion<'a>(
    snapshot: &'a PaneSnapshot,
    initial: &InitialAnchor,
    expected: &str,
) -> Result<&'a str, &'static str> {
    let cursor_row = snapshot
        .rows
        .get(snapshot.cursor_y)
        .ok_or("tmux cursor row out of bounds")?;
    let (before_cursor, after_cursor) = slice_at_col(cursor_row, snapshot.cursor_x)
        .ok_or("tmux cursor column does not align with characters")?;
    let after_trimmed = after_cursor.trim_end_matches(' ');

    if expected.is_empty() {
        if snapshot.cursor_x == initial.cursor_x && before_cursor == initial.prefix {
            return Ok(after_trimmed);
        }
        return Err("tmux cursor did not return to starting prefix");
    }

    if let Some(inserted) = before_cursor.strip_prefix(&initial.prefix)
        && inserted == expected
    {
        return Ok(after_trimmed);
    }

    if snapshot.cursor_y == 0 {
        return Err("tmux text mismatch");
    }
    let max_rows = (expected.chars().count().saturating_mul(2) / (snapshot.width / 2).max(1))
        .saturating_add(4);
    let min_start = snapshot.cursor_y.saturating_sub(max_rows);
    for start_y in (min_start..snapshot.cursor_y).rev() {
        let Some((row_prefix, row_tail)) = slice_at_col(&snapshot.rows[start_y], initial.cursor_x)
        else {
            continue;
        };
        if row_prefix != initial.prefix {
            continue;
        }
        if matches_hard_wrap(
            &snapshot.rows[start_y..=snapshot.cursor_y],
            row_tail,
            before_cursor,
            expected,
        ) || matches_soft_wrap(
            &snapshot.rows[start_y..=snapshot.cursor_y],
            row_tail,
            before_cursor,
            initial.cursor_x,
            expected,
        ) {
            return Ok(after_trimmed);
        }
    }
    Err("tmux text mismatch")
}

fn matches_hard_wrap(
    rows: &[String],
    first_tail: &str,
    last_before_cursor: &str,
    expected: &str,
) -> bool {
    let Some(mut rem) = expected.strip_prefix(first_tail) else {
        return false;
    };
    for middle in &rows[1..rows.len() - 1] {
        let Some(next) = rem.strip_prefix(middle.as_str()) else {
            return false;
        };
        rem = next;
    }
    rem == last_before_cursor
}

// Soft-wrapped continuation rows may share a leading-space gutter up to
// `start_col`, and a word break may consume one space from `expected`.
fn matches_soft_wrap(
    rows: &[String],
    first_tail: &str,
    last_before_cursor: &str,
    start_col: usize,
    expected: &str,
) -> bool {
    let first = first_tail.trim_end_matches(' ');
    let Some(mut rem) = expected.strip_prefix(first) else {
        return false;
    };
    let mut prev_non_empty = !first.is_empty();

    let first_cont = if rows.len() == 2 {
        last_before_cursor
    } else {
        rows[1].trim_end_matches(' ')
    };
    let indent = first_cont
        .bytes()
        .take_while(|&b| b == b' ')
        .count()
        .min(start_col);

    for (index, row) in rows.iter().enumerate().skip(1) {
        let is_last = index == rows.len() - 1;
        let raw = if is_last {
            last_before_cursor
        } else {
            row.trim_end_matches(' ')
        };
        if !raw
            .as_bytes()
            .get(..indent)
            .is_some_and(|prefix| prefix.iter().all(|&b| b == b' '))
        {
            return false;
        }
        let piece = &raw[indent..];
        if !is_last && piece.is_empty() {
            return false;
        }
        let next = if !piece.is_empty()
            && let Some(direct) = rem.strip_prefix(piece)
        {
            direct
        } else if prev_non_empty
            && let Some(after_space) = rem.strip_prefix(' ')
            && let Some(after_piece) = after_space.strip_prefix(piece)
        {
            after_piece
        } else {
            return false;
        };
        rem = next;
        prev_non_empty = !piece.is_empty();
    }
    rem.is_empty()
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::delivery::macos::undo::Candidate;
    use unicode_width::UnicodeWidthStr;

    fn padded(text: &str, width: usize) -> String {
        let w = UnicodeWidthStr::width(text);
        assert!(w <= width, "row {text:?} exceeds width {width}");
        format!("{text}{}", " ".repeat(width - w))
    }

    fn snapshot_with(
        width: usize,
        rows: Vec<String>,
        cursor_x: usize,
        cursor_y: usize,
    ) -> PaneSnapshot {
        PaneSnapshot {
            server: 42,
            session_id: "$0".into(),
            window_id: "@0".into(),
            pane_id: "%0".into(),
            pane_active: true,
            window_active: true,
            in_mode: false,
            input_off: false,
            dead: false,
            synchronized: false,
            session_attached: 1,
            cursor_visible: true,
            alternate_on: false,
            width,
            height: rows.len(),
            cursor_x,
            cursor_y,
            pane_pid: 100,
            command: "omp".into(),
            rows,
        }
    }

    fn anchor_with(
        width: usize,
        rows: Vec<String>,
        cursor_x: usize,
        cursor_y: usize,
    ) -> InitialAnchor {
        let snap = snapshot_with(width, rows, cursor_x, cursor_y);
        InitialAnchor::from_snapshot(&snap, 42, "%0").unwrap()
    }

    fn undo_taken() -> DictationUndo {
        let undo = DictationUndo::default();
        *undo.0.candidate.lock().unwrap() = Candidate::Verifying { field: None };
        undo
    }

    fn run_remover(
        initial: &InitialAnchor,
        text: &str,
        undo: &DictationUndo,
        capture: impl FnMut(Duration) -> Result<PaneSnapshot, &'static str>,
        send_backspaces: impl FnMut(&str, usize, Duration) -> Result<(), BackspaceError>,
    ) -> UndoOutcome {
        let clock = Cell::new(Instant::now());
        let mut remover = Remover {
            undo,
            now: || clock.get(),
            sleep: |d| clock.set(clock.get() + d),
            in_front: || true,
            capture,
            send_backspaces,
        };
        remover.remove(initial, text)
    }

    #[test]
    fn header_parser_rejects_malformed_or_injected_identifiers() {
        let valid_row = padded("╰─ ", 20);
        let valid = format!("42|$0|@0|%0|1|1|0|0|0|0|1|1|0|20|1|3|0|100|omp\n{valid_row}\n");
        let parsed = PaneSnapshot::parse(&valid).expect("valid snapshot");
        assert_eq!(parsed.command, "omp");
        assert_eq!(parsed.cursor_x, 3);
        assert_eq!(parsed.rows.len(), 1);

        for bad in [
            format!("42|$0|@0|%0;bad|1|1|0|0|0|0|1|1|0|20|1|3|0|100|omp\n{valid_row}\n"),
            format!("42|bad|@0|%0|1|1|0|0|0|0|1|1|0|20|1|3|0|100|omp\n{valid_row}\n"),
            format!("42|$0|@0|%0|2|1|0|0|0|0|1|1|0|20|1|3|0|100|omp\n{valid_row}\n"),
            format!("42|$0|@0|%0|1|1|0|0|0|0|1|1|0|20|2|3|0|100|omp\n{valid_row}\n"),
            format!("42|$0|@0|%0|1|1|0|0|0|0|1|1|0|20|1|21|0|100|omp\n{valid_row}\n"),
        ] {
            assert!(PaneSnapshot::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn slice_at_col_keeps_combining_marks_with_preceding_cell() {
        let row = "cafe\u{0301} hi   ";
        assert_eq!(slice_at_col(row, 0), Some(("", row)));
        assert_eq!(slice_at_col(row, 4), Some(("cafe\u{0301}", " hi   ")));
        let emoji_row = "a❤\u{fe0f}b ";
        assert_eq!(slice_at_col(emoji_row, 2), Some(("a❤\u{fe0f}", "b ")));
    }

    #[test]
    fn single_line_mid_draft_and_unicode_removal_restores_exact_draft() {
        let width = 40;
        let initial = anchor_with(width, vec![padded("╰─ send  today", width)], 8, 0);
        let text = "café 🚀 ";
        let state = RefCell::new(snapshot_with(
            width,
            vec![padded("╰─ send café 🚀  today", width)],
            16,
            0,
        ));
        let sent = RefCell::new(Vec::new());
        let undo = undo_taken();

        let outcome = run_remover(
            &initial,
            text,
            &undo,
            |_| Ok(state.borrow().clone()),
            |guard, count, _| {
                assert!(guard.contains("pane_synchronized"));
                sent.borrow_mut().push(count);
                let mut snap = state.borrow_mut();
                if count == 2 {
                    snap.rows[0] = padded("╰─ send café  today", width);
                    snap.cursor_x = 13;
                } else if count == 5 {
                    snap.rows[0] = padded("╰─ send  today", width);
                    snap.cursor_x = 8;
                } else {
                    panic!("unexpected backspace count {count}");
                }
                Ok(())
            },
        );
        assert_eq!(outcome, UndoOutcome::Removed);
        assert_eq!(*sent.borrow(), vec![2, 5]);
    }

    #[test]
    fn omp_soft_wrap_hard_wrap_and_blank_row_rejection() {
        let width = 30;
        let initial = anchor_with(
            width,
            vec![
                padded("", width),
                padded("╰─ send  today", width),
                padded("", width),
            ],
            8,
            1,
        );
        let text = "the report wraps onto next ";
        let state = RefCell::new(snapshot_with(
            width,
            vec![
                padded("output scrolled", width),
                padded("╰─ send the report wraps", width),
                padded("   onto next  today", width),
            ],
            13,
            2,
        ));
        let sent = RefCell::new(Vec::new());
        let undo = undo_taken();

        let outcome = run_remover(
            &initial,
            text,
            &undo,
            |_| Ok(state.borrow().clone()),
            |_, count, _| {
                sent.borrow_mut().push(count);
                let mut snap = state.borrow_mut();
                if count == 2 {
                    snap.rows[2] = padded("   onto nex today", width);
                    snap.cursor_x = 11;
                } else if count == text.chars().count() - 2 {
                    snap.rows[1] = padded("╰─ send  today", width);
                    snap.rows[2] = padded("", width);
                    snap.cursor_x = 8;
                    snap.cursor_y = 1;
                } else {
                    panic!("unexpected count {count}");
                }
                Ok(())
            },
        );
        assert_eq!(outcome, UndoOutcome::Removed);
        assert_eq!(*sent.borrow(), vec![2, text.chars().count() - 2]);

        let blank_below = snapshot_with(
            width,
            vec![padded("╰─ send hello", width), padded("", width)],
            3,
            1,
        );
        assert!(match_insertion(&blank_below, &initial, "hello").is_err());
        let blank_middle = snapshot_with(
            width,
            vec![
                padded("╰─ send hello", width),
                padded("", width),
                padded("   world", width),
            ],
            8,
            2,
        );
        assert!(match_insertion(&blank_middle, &initial, "hello world").is_err());

        let zsh_anchor = anchor_with(20, vec![padded("$ keep: ", 20), padded("", 20)], 8, 0);
        let zsh_wrapped = snapshot_with(
            20,
            vec!["$ keep: hello world ".into(), padded("next line", 20)],
            9,
            1,
        );
        assert_eq!(
            match_insertion(&zsh_wrapped, &zsh_anchor, "hello world next line"),
            Ok("")
        );
    }

    #[test]
    fn mid_draft_wrapped_suffix_pulling_back_still_confirms_probe_and_restore() {
        let width = 30;
        let initial = anchor_with(
            width,
            vec![padded("╰─ send  today soon", width), padded("", width)],
            8,
            0,
        );
        let text = "the report ";
        let state = RefCell::new(snapshot_with(
            width,
            vec![
                padded("╰─ send the report  today", width),
                padded("   soon", width),
            ],
            19,
            0,
        ));
        let undo = undo_taken();
        let outcome = run_remover(
            &initial,
            text,
            &undo,
            |_| Ok(state.borrow().clone()),
            |_, count, _| {
                let mut snap = state.borrow_mut();
                if count == 2 {
                    snap.rows[0] = padded("╰─ send the repor today soon", width);
                    snap.rows[1] = padded("", width);
                    snap.cursor_x = 17;
                } else {
                    snap.rows[0] = padded("╰─ send  today soon", width);
                    snap.cursor_x = 8;
                }
                Ok(())
            },
        );
        assert_eq!(outcome, UndoOutcome::Removed);
    }

    #[test]
    fn vim_normal_mode_probe_aborts_and_mid_redraw_retries() {
        for (text, cursor_x, expected_probe, after_cursor_x) in [
            ("hello", 13, 1, 12),
            ("hello ", 14, 2, 12),
            ("a ", 10, 2, 8),
        ] {
            let width = 30;
            let initial = anchor_with(width, vec![padded("$ keep: ", width)], 8, 0);
            let row = padded(&format!("$ keep: {text}"), width);
            let state = RefCell::new(snapshot_with(width, vec![row], cursor_x, 0));
            let sent = RefCell::new(Vec::new());
            let undo = undo_taken();

            let outcome = run_remover(
                &initial,
                text,
                &undo,
                |_| Ok(state.borrow().clone()),
                |_, count, _| {
                    sent.borrow_mut().push(count);
                    state.borrow_mut().cursor_x = after_cursor_x;
                    Ok(())
                },
            );
            assert_eq!(outcome, UndoOutcome::Unconfirmed, "text {text:?}");
            assert_eq!(*sent.borrow(), vec![expected_probe], "text {text:?}");
            assert_eq!(
                undo.0.refusal.get(),
                Some(&"terminal probe did not delete text")
            );
        }

        // First post-probe snapshot moves the cursor before clearing the cell.
        let width = 30;
        let initial = anchor_with(width, vec![padded("$ keep: ", width)], 8, 0);
        let step = Cell::new(0usize);
        let undo = undo_taken();
        let outcome = run_remover(
            &initial,
            "hi",
            &undo,
            |_| {
                let s = step.get();
                match s {
                    0 => Ok(snapshot_with(
                        width,
                        vec![padded("$ keep: hi", width)],
                        10,
                        0,
                    )),
                    1 => {
                        step.set(2);
                        Ok(snapshot_with(
                            width,
                            vec![padded("$ keep: hi", width)],
                            9,
                            0,
                        ))
                    }
                    2 => Ok(snapshot_with(width, vec![padded("$ keep: h", width)], 9, 0)),
                    _ => Ok(snapshot_with(width, vec![padded("$ keep: ", width)], 8, 0)),
                }
            },
            |_, count, _| {
                if count == 1 && step.get() == 0 {
                    step.set(1);
                } else {
                    step.set(3);
                }
                Ok(())
            },
        );
        assert_eq!(outcome, UndoOutcome::Removed);
    }

    #[test]
    fn only_a_refusal_before_the_probe_leaves_the_insertion_untouched() {
        let width = 30;
        let initial = anchor_with(width, vec![padded("$ ", width)], 2, 0);
        let moved = BackspaceError::Refused("tmux pane changed before backspace");
        let timeout = BackspaceError::Unconfirmed("tmux did not answer");
        for (probe_sent, error, expected) in [
            (false, moved, UndoOutcome::Refused),
            (false, timeout, UndoOutcome::Unconfirmed),
            (true, moved, UndoOutcome::Unconfirmed),
        ] {
            let undo = undo_taken();
            let probed = Cell::new(false);
            let outcome = run_remover(
                &initial,
                "hi",
                &undo,
                |_| {
                    let row = if probed.get() { "$ h" } else { "$ hi" };
                    Ok(snapshot_with(width, vec![padded(row, width)], row.len(), 0))
                },
                |_, _, _| {
                    if probe_sent && !probed.replace(true) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                },
            );
            assert_eq!(outcome, expected);
            assert_eq!(undo.0.refusal.get(), Some(&error.reason()));
        }
    }

    #[test]
    fn unsafe_tmux_states_refuse_before_sending_any_backspace() {
        let width = 30;
        let initial = anchor_with(width, vec![padded("╰─ ", width)], 3, 0);
        let base = snapshot_with(width, vec![padded("╰─ hello", width)], 8, 0);

        type Mutate = fn(&mut PaneSnapshot);
        let mutations: [(&str, Mutate); 7] = [
            ("tmux pane synchronized", |s| s.synchronized = true),
            ("multiple tmux clients attached", |s| s.session_attached = 2),
            ("tmux cursor hidden", |s| s.cursor_visible = false),
            ("tmux foreground program changed", |s| {
                s.command = "vim".into();
            }),
            ("tmux pane resized", |s| s.width = 31),
            ("tmux alternate screen changed", |s| s.alternate_on = true),
            ("tmux pane in mode", |s| s.in_mode = true),
        ];

        for (expected_reason, mutate) in mutations {
            let mut snap = base.clone();
            mutate(&mut snap);
            let undo = undo_taken();
            let outcome = run_remover(
                &initial,
                "hello",
                &undo,
                |_| Ok(snap.clone()),
                |_, _, _| panic!("must not send backspace on {expected_reason}"),
            );
            assert_eq!(outcome, UndoOutcome::Refused);
            assert_eq!(undo.0.refusal.get(), Some(&expected_reason));
        }
    }

    #[test]
    fn empty_prompt_placeholder_redraw_still_confirms_undo() {
        let width = 40;
        let hint = "╰─                    ⇧⇥ thinking effort";
        let initial = anchor_with(width, vec![padded(hint, width)], 3, 0);
        let state = RefCell::new(snapshot_with(width, vec![padded("╰─ hi", width)], 5, 0));
        let undo = undo_taken();

        let outcome = run_remover(
            &initial,
            "hi",
            &undo,
            |_| Ok(state.borrow().clone()),
            |_, count, _| {
                let mut snap = state.borrow_mut();
                if count == 1 && snap.cursor_x == 5 {
                    snap.rows[0] = padded("╰─ h", width);
                    snap.cursor_x = 4;
                } else {
                    snap.rows[0] = padded(hint, width);
                    snap.cursor_x = 3;
                }
                Ok(())
            },
        );
        assert_eq!(outcome, UndoOutcome::Removed);
    }

    #[test]
    fn multi_scalar_graphemes_whitespace_only_and_reserved_return_refuse_before_sending() {
        let width = 30;
        let initial = anchor_with(width, vec![padded("╰─ ", width)], 3, 0);

        for bad in ["   ", "e\u{0301}", "👨\u{200d}👩\u{200d}👧"] {
            let undo = undo_taken();
            let outcome = run_remover(
                &initial,
                bad,
                &undo,
                |_| panic!("must reject {bad:?} before capture"),
                |_, _, _| panic!("must reject {bad:?} before send"),
            );
            assert_eq!(outcome, UndoOutcome::Refused);
        }

        let undo = undo_taken();
        let snap = snapshot_with(width, vec![padded("╰─ hi", width)], 5, 0);
        let saw_capture = Cell::new(false);
        let outcome = run_remover(
            &initial,
            "hi",
            &undo,
            |_| {
                if !saw_capture.replace(true) {
                    assert!(undo.reserve_return());
                }
                Ok(snap.clone())
            },
            |_, _, _| panic!("reserved return must prevent deletion"),
        );
        assert_eq!(outcome, UndoOutcome::Refused);
    }

    #[test]
    #[ignore = "requires tmux and a pseudo-terminal"]
    fn live_tmux_undo_removes_zsh_dictation_and_aborts_on_vicmd_and_sync() {
        use std::process::{Command, Stdio};

        use aria_primitives::process::ChildProcess;

        use crate::delivery::macos::terminal::TestServer;

        let test = TestServer::start();
        test.run(&[
            "respawn-pane",
            "-k",
            "-t",
            "%0",
            "PS1='PROMPT$ ' KEYTIMEOUT=1 ZDOTDIR=/nonexistent /bin/zsh -f",
        ]);
        let mut command = Command::new("/usr/bin/script");
        command
            .env_clear()
            .env("TERM", "xterm-256color")
            .args(["-q", "/dev/null"])
            .arg(&test.tmux)
            .arg("-S")
            .arg(&test.socket)
            .args(["attach-session", ";", "wait-for", "-S", "attached"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _client = ChildProcess::spawn(&mut command).unwrap();
        test.run(&["wait-for", "attached"]);
        thread::sleep(Duration::from_millis(300));

        let server: i32 = test
            .run(&["display-message", "-p", "#{pid}"])
            .trim()
            .parse()
            .unwrap();
        let client_pid: i32 = test
            .run(&["list-clients", "-F", "#{client_pid}"])
            .trim()
            .parse()
            .unwrap();
        let pane = TmuxPane::for_test(
            test.tmux.clone(),
            test.socket.clone(),
            server,
            "%0".into(),
            client_pid,
        );
        let format = capture_format();
        let capture = |cancel: &CancelToken| {
            let raw = pane.capture(&format, Duration::from_secs(1), cancel)?;
            PaneSnapshot::parse(&raw)
        };
        let paste = |text: &str| {
            test.run(&["set-buffer", "-b", "aria-live-test", text]);
            test.run(&[
                "paste-buffer",
                "-p",
                "-d",
                "-b",
                "aria-live-test",
                "-t",
                "%0",
            ]);
        };

        let capture_initial_anchor = || {
            let header = PaneSnapshot::parse_header(
                &pane
                    .capture_header(&format, TMUX_CALL_TIMEOUT, &CancelToken::never())
                    .unwrap(),
            )
            .unwrap();
            let line = PaneSnapshot::parse_line(
                &pane
                    .capture_line(
                        &format,
                        header.cursor_y,
                        TMUX_CALL_TIMEOUT,
                        &CancelToken::never(),
                    )
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                line.rows.len(),
                1,
                "initial capture must read only the cursor row"
            );
            InitialAnchor::from_cursor_line(&line, server, "%0", header.cursor_y).unwrap()
        };

        let run_live = |anchor: &InitialAnchor, text: &str, undo: &DictationUndo| {
            let mut remover = Remover {
                undo,
                now: Instant::now,
                sleep: thread::sleep,
                in_front: || true,
                capture: |_| capture(undo.cancel()),
                send_backspaces: |guard: &str, count, timeout| {
                    pane.send_backspaces(guard, count, timeout, undo.cancel())
                },
            };
            remover.remove(anchor, text)
        };

        paste("keep: ");
        thread::sleep(Duration::from_millis(100));
        let initial = capture_initial_anchor();
        for chunk in ["hel", "lo ", "wor", "ld "] {
            paste(chunk);
            thread::sleep(Duration::from_millis(20));
        }
        let undo = undo_taken();
        assert_eq!(
            run_live(&initial, "hello world ", &undo),
            UndoOutcome::Removed
        );
        let after = capture(&CancelToken::never()).unwrap();
        assert_eq!(after.cursor_x, initial.cursor_x);
        assert_eq!(
            slice_at_col(&after.rows[after.cursor_y], after.cursor_x)
                .unwrap()
                .0,
            "PROMPT$ keep: "
        );

        test.run(&["split-window", "-d", "/bin/cat", "-u"]);
        test.run(&["set-window-option", "synchronize-panes", "on"]);
        paste("sync ");
        thread::sleep(Duration::from_millis(100));
        let undo = undo_taken();
        assert_eq!(run_live(&initial, "sync ", &undo), UndoOutcome::Refused);
        assert_eq!(undo.0.refusal.get(), Some(&"tmux pane synchronized"));
        test.run(&["set-window-option", "synchronize-panes", "off"]);
        test.run(&["kill-pane", "-t", "%1"]);

        test.run(&["send-keys", "-t", "%0", "C-u", "bindkey -v", "Enter"]);
        thread::sleep(Duration::from_millis(150));
        paste("keep:");
        test.run(&["send-keys", "-t", "%0", "Escape"]);
        thread::sleep(Duration::from_millis(150));
        let vi_initial = capture_initial_anchor();
        paste("hello");
        thread::sleep(Duration::from_millis(150));
        let undo = undo_taken();
        assert_eq!(
            run_live(&vi_initial, "hello", &undo),
            UndoOutcome::Unconfirmed
        );
        assert_eq!(
            undo.0.refusal.get(),
            Some(&"terminal probe did not delete text")
        );
        let vi_after = capture(&CancelToken::never()).unwrap();
        assert!(vi_after.rows[vi_after.cursor_y].contains("keephello:"));
    }

    #[test]
    fn cursor_line_anchor_reads_only_the_captured_row_and_rejects_vertical_movement() {
        let mut snap = snapshot_with(40, vec![padded("$ prompt: hi", 40)], 10, 2);
        let anchor = InitialAnchor::from_cursor_line(&snap, 42, "%0", 2).unwrap();
        assert_eq!(anchor.prefix, "$ prompt: ");
        assert_eq!(anchor.after, "hi");

        assert_eq!(
            InitialAnchor::from_cursor_line(&snap, 42, "%0", 3),
            Err("tmux cursor moved during initial capture")
        );
        snap.rows.clear();
        assert_eq!(
            InitialAnchor::from_cursor_line(&snap, 42, "%0", 2),
            Err("tmux cursor row missing")
        );
    }
}
