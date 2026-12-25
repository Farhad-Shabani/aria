use cidre::ax;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthChar;

use super::DictationUndo;
use super::cursor::CursorInsertion;
use super::screen::ScreenInsertion;
use super::tmux::TmuxInsertion;
use crate::delivery::{MAX_TEXT_BYTES, Rect, UndoOutcome};

const MAX_TRAILING_SPACES_FOR_PROBE: usize = 4;

pub(super) enum Terminal {
    Tmux(Box<TmuxInsertion>),
    Screen(ScreenInsertion),
    Cursor(CursorInsertion),
}

impl Terminal {
    pub(super) fn field(&self) -> Option<&ax::UiElement> {
        match self {
            Self::Tmux(insertion) => insertion.field(),
            Self::Screen(insertion) => Some(insertion.field()),
            Self::Cursor(insertion) => Some(insertion.field()),
        }
    }

    pub(super) fn has_text(&self) -> bool {
        match self {
            Self::Tmux(insertion) => insertion.has_text(),
            Self::Screen(insertion) => insertion.has_text(),
            Self::Cursor(insertion) => insertion.has_text(),
        }
    }

    /// Whether undo would notice a caret the person moved.
    pub(super) fn reports_caret(&self) -> bool {
        matches!(self, Self::Tmux(_))
    }

    pub(super) fn follow(&mut self, cursor: Rect) {
        if let Self::Cursor(insertion) = self {
            insertion.follow(cursor);
        }
    }

    pub(super) fn append(&mut self, text: &str) -> Result<(), &'static str> {
        match self {
            Self::Tmux(insertion) => insertion.append(text),
            Self::Screen(insertion) => insertion.append(text),
            Self::Cursor(insertion) => insertion.append(text),
        }
    }

    pub(super) fn remove(self, undo: &DictationUndo) -> UndoOutcome {
        match self {
            Self::Tmux(insertion) => insertion.remove(undo),
            Self::Screen(insertion) => insertion.remove(undo),
            Self::Cursor(insertion) => insertion.remove(undo),
        }
    }
}

pub(super) fn append_typed(typed: &mut String, text: &str) -> Result<(), &'static str> {
    if text.len() > MAX_TEXT_BYTES - typed.len() {
        return Err("insertion too large");
    }
    let has_cells = |ch| UnicodeWidthChar::width(ch).is_some_and(|w| w == 1 || w == 2);
    if !text.chars().all(|ch| !ch.is_control() && has_cells(ch)) {
        return Err("non-undoable terminal characters");
    }
    typed.push_str(text);
    Ok(())
}

// Cross trailing spaces plus the last non-space char so Vim Normal mode
// (which moves left without deleting) leaves a visible char after the cursor.
pub(super) fn probe_count(text: &str) -> Result<usize, &'static str> {
    if !text.graphemes(true).all(|g| g.chars().count() == 1) {
        return Err("multi-scalar grapheme in terminal insertion");
    }
    let total = text.chars().count();
    let trailing_spaces = text.chars().rev().take_while(|&c| c == ' ').count();
    if trailing_spaces >= total || trailing_spaces > MAX_TRAILING_SPACES_FOR_PROBE {
        return Err("insertion cannot be probed safely");
    }
    Ok(trailing_spaces + 1)
}
