//! What a dictation shows of the words heard but not typed: the preview's
//! parts, and the ghost drawn from them at the caret.

use std::sync::Arc;

use aria_kit::transcription::{Attachment, Caret, Ending, Lead, Spacing};
use aria_platform::delivery::Placement;
use unicode_segmentation::UnicodeSegmentation;

use super::{Backlog, GhostSnapshot, Paced, RecordingId};

/// Each caption field has its own limit. The ghost has one for its entire text.
const PREVIEW_CHARACTERS: usize = 2_048;

/// The ghost adds the paced backlog before these words. Captions don't.
#[derive(Default)]
pub(super) struct Preview {
    pub(super) deferred: Option<String>,
    pub(super) gate: String,
}

impl Preview {
    pub(super) fn text(&self) -> String {
        match (self.deferred.as_deref(), self.gate.as_str()) {
            (None, gate) => gate.to_owned(),
            (Some(deferred), "") => deferred.to_owned(),
            (Some(deferred), gate) => format!("{deferred} {gate}"),
        }
    }
}

pub(super) fn caption_suffix(text: &str) -> Arc<str> {
    let start = text
        .char_indices()
        .rev()
        .nth(PREVIEW_CHARACTERS - 1)
        .map_or(0, |(index, _)| index);
    Arc::from(&text[start..])
}

enum Anchor {
    Unplaced,
    /// Placement was skipped while the field lagged or after a move/retry, so
    /// it should be read once the field settles.
    Deferred,
    Placed(Placement),
}

/// The ghost a client draws: text starting at its placement, with paced
/// letters solidifying in place until the next `show` re-reads the caret.
pub(super) struct Ghost {
    recording: RecordingId,
    shown: Option<GhostSnapshot>,
    anchor: Anchor,
    /// Text typed since `placement` was read.
    typed: String,
    backlog: String,
    caret: Caret,
}

impl Ghost {
    pub(super) fn new(recording: RecordingId) -> Self {
        Self {
            recording,
            shown: None,
            anchor: Anchor::Unplaced,
            typed: String::new(),
            backlog: String::new(),
            caret: Caret::default(),
        }
    }

    pub(super) fn needs_placement(&self) -> bool {
        matches!(self.anchor, Anchor::Deferred)
    }

    pub(super) fn is_placed(&self) -> bool {
        matches!(self.anchor, Anchor::Placed(_))
    }

    /// The preview or the backlog changed. The ghost starts again at the
    /// caret `place` reads, unless the field still lags a paced post: its
    /// caret lags too, so the ghost keeps where it stands.
    pub(super) fn show(
        &mut self,
        backlog: Option<Backlog>,
        caret: Caret,
        place: impl FnOnce() -> Option<Placement>,
        preview: &str,
    ) -> Option<GhostSnapshot> {
        let keep_placement = backlog
            .as_ref()
            .is_some_and(|backlog| backlog.keep_placement);
        self.backlog = backlog.map(|backlog| backlog.text).unwrap_or_default();
        if !keep_placement {
            self.typed.clear();
            self.caret = caret;
            // Nothing to draw skips the Accessibility read.
            self.anchor = if self.backlog.is_empty() && preview.is_empty() {
                Anchor::Unplaced
            } else {
                place().map_or(Anchor::Unplaced, Anchor::Placed)
            };
        } else if !matches!(self.anchor, Anchor::Placed(_)) {
            self.caret = caret;
            if !self.backlog.is_empty() || !preview.is_empty() {
                self.anchor = Anchor::Deferred;
            }
        }
        self.snapshot(preview)
    }

    pub(super) fn follow(&mut self, paced: &Paced, preview: &str) -> Option<GhostSnapshot> {
        if !paced.moved && self.backlog.starts_with(&paced.text) {
            if matches!(self.anchor, Anchor::Placed(_)) {
                self.typed.push_str(&paced.text);
            } else {
                advance_caret(&mut self.caret, &paced.text);
            }
            self.backlog.drain(..paced.text.len());
        } else {
            self.forget();
            if !preview.is_empty() {
                self.anchor = Anchor::Deferred;
            }
        }
        self.snapshot(preview)
    }

    pub(super) fn clear(&mut self) -> Option<GhostSnapshot> {
        self.forget();
        self.shown.as_ref()?;
        self.snapshot("")
    }

    /// The client hid its ghost on its own, as on a stage it clears on.
    pub(super) fn hidden(&mut self) {
        self.forget();
        self.shown = Some(self.drawn(Arc::from(""), 0));
    }

    fn forget(&mut self) {
        self.anchor = Anchor::Unplaced;
        self.typed.clear();
        self.backlog.clear();
        self.caret = Caret::default();
    }

    fn snapshot(&mut self, preview: &str) -> Option<GhostSnapshot> {
        if self.backlog.is_empty() && preview.is_empty() {
            self.anchor = Anchor::Unplaced;
            self.typed.clear();
            self.caret = Caret::default();
        }
        let mut text = format!("{}{}", self.typed, self.backlog);
        if !preview.is_empty() {
            let mut caret = self.caret;
            if !text.is_empty() {
                advance_caret(&mut caret, &text);
            }
            text.push_str(&caret.insert_open(preview));
        }
        let end = grapheme_prefix_within(&text, PREVIEW_CHARACTERS);
        let text: Arc<str> = Arc::from(&text[..end]);
        // The cut keeps at most PREVIEW_CHARACTERS scalars, which fit.
        let typed_scalars = self.typed.chars().count().min(text.chars().count()) as u32;
        let ghost = self.drawn(text, typed_scalars);
        if self.shown.as_ref() == Some(&ghost) {
            return None;
        }
        self.shown = Some(ghost.clone());
        Some(ghost)
    }

    fn drawn(&self, text: Arc<str>, typed_scalars: u32) -> GhostSnapshot {
        let placement = match &self.anchor {
            Anchor::Placed(placement) => Some(placement.clone()),
            Anchor::Unplaced | Anchor::Deferred => None,
        };
        GhostSnapshot {
            recording: self.recording,
            placement,
            text,
            typed_scalars,
        }
    }
}

fn advance_caret(caret: &mut Caret, text: &str) {
    let _ = caret.insert_with(
        text,
        Spacing {
            attachment: Attachment::Joined,
            lead: Lead::Own,
            ending: Ending::Open,
        },
    );
}

fn grapheme_prefix_within(text: &str, max_scalars: usize) -> usize {
    let mut scalars = 0;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let count = grapheme.chars().count();
        if scalars + count > max_scalars {
            return index;
        }
        scalars += count;
        end = index + grapheme.len();
    }
    end
}

#[cfg(test)]
mod tests {
    use aria_platform::delivery::Rect;

    use super::*;

    fn placed(x: f64) -> Option<Placement> {
        Some(Placement {
            caret: Rect {
                x,
                y: 0.0,
                width: 1.0,
                height: 16.0,
            },
            field: None,
            font: None,
        })
    }

    fn backlog(text: &str, keep_placement: bool) -> Option<Backlog> {
        Some(Backlog {
            text: text.to_owned(),
            keep_placement,
        })
    }

    fn typed(text: &str) -> Paced {
        Paced {
            text: text.to_owned(),
            ..Paced::default()
        }
    }

    #[test]
    fn typed_letters_solidify_where_the_ghost_was_placed() {
        let mut ghost = Ghost::new(RecordingId(1));
        let shown = ghost
            .show(
                backlog("hello", false),
                Caret::default(),
                || placed(10.0),
                "world",
            )
            .unwrap();
        assert_eq!(
            (shown.text.as_ref(), shown.typed_scalars),
            ("hello world", 0)
        );

        let shown = ghost.follow(&typed("he"), "world").unwrap();
        assert_eq!(
            (shown.text.as_ref(), shown.typed_scalars),
            ("hello world", 2)
        );
        assert_eq!(shown.placement, placed(10.0));
    }

    #[test]
    fn a_lagging_field_keeps_the_ghost_where_it_stands() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(
            backlog("hello", false),
            Caret::default(),
            || placed(10.0),
            "",
        );
        let _ = ghost.follow(&typed("he"), "");

        let shown = ghost
            .show(
                backlog("llo", true),
                Caret::between("he", ""),
                || panic!("a lagging caret isn't read"),
                "there",
            )
            .unwrap();
        assert_eq!(
            (shown.text.as_ref(), shown.typed_scalars),
            ("hello there", 2)
        );

        let shown = ghost
            .show(
                backlog("llo", false),
                Caret::between("he", ""),
                || placed(40.0),
                "there",
            )
            .unwrap();
        assert_eq!((shown.text.as_ref(), shown.typed_scalars), ("llo there", 0));
        assert_eq!(shown.placement, placed(40.0));
    }

    #[test]
    fn an_unplaced_ghost_waits_for_the_field_before_reading_the_caret() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(backlog("hello", false), Caret::default(), || None, "");
        let shown = ghost
            .show(
                backlog("hello", true),
                Caret::default(),
                || panic!("stale caret"),
                "there",
            )
            .unwrap();
        assert_eq!(shown.placement, None);
    }

    #[test]
    fn an_unplaced_ghost_keeps_the_untyped_suffix() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(backlog("hello", false), Caret::default(), || None, "");
        let shown = ghost.follow(&typed("he"), "").unwrap();
        assert_eq!(shown.placement, None);
        assert_eq!(shown.text.as_ref(), "llo");
    }

    #[test]
    fn a_ghost_with_no_caret_shows_nowhere() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(
            backlog("hello", false),
            Caret::default(),
            || placed(10.0),
            "",
        );

        let shown = ghost
            .show(backlog("hello", false), Caret::default(), || None, "")
            .unwrap();
        assert_eq!(shown.placement, None);
    }

    #[test]
    fn typing_at_a_moved_caret_drops_the_ghost_placement() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(
            backlog("hello", false),
            Caret::default(),
            || placed(10.0),
            "next",
        );

        let moved = Paced {
            moved: true,
            ..typed("hello")
        };
        let shown = ghost.follow(&moved, "next").unwrap();
        assert_eq!(shown.placement, None);
    }

    #[test]
    fn the_same_ghost_is_sent_once() {
        let mut ghost = Ghost::new(RecordingId(1));
        assert!(
            ghost
                .show(None, Caret::default(), || placed(10.0), "hello")
                .is_some()
        );
        assert!(
            ghost
                .show(None, Caret::default(), || placed(10.0), "hello")
                .is_none()
        );
        assert!(ghost.clear().is_some());
        assert!(ghost.clear().is_none());

        ghost.hidden();
        assert!(ghost.clear().is_none(), "the client hid it already");
    }

    #[test]
    fn a_long_ghost_keeps_its_start_where_it_is_placed() {
        let mut ghost = Ghost::new(RecordingId(1));
        let long = format!("a{}", "é".repeat(3_000));
        let shown = ghost
            .show(None, Caret::default(), || placed(10.0), &long)
            .unwrap();
        assert_eq!(shown.text.chars().count(), PREVIEW_CHARACTERS);
        assert!(shown.text.starts_with("aé"));
    }

    #[test]
    fn a_long_ghost_never_splits_a_grapheme_at_the_limit() {
        let mut ghost = Ghost::new(RecordingId(1));
        let long = format!("{}e\u{0301}x", "a".repeat(PREVIEW_CHARACTERS - 1));
        let shown = ghost
            .show(None, Caret::default(), || placed(10.0), &long)
            .unwrap();
        assert_eq!(shown.text.chars().count(), PREVIEW_CHARACTERS - 1);
        assert!(!shown.text.ends_with('e'));
    }

    #[test]
    fn an_unplaced_ghost_marks_deferred_placement_until_settled() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(
            backlog("hello", true),
            Caret::default(),
            || panic!("stale caret"),
            "",
        );
        assert!(ghost.needs_placement());

        let shown = ghost
            .show(
                backlog("hello", false),
                Caret::default(),
                || placed(20.0),
                "",
            )
            .unwrap();
        assert!(!ghost.needs_placement());
        assert_eq!(shown.placement, placed(20.0));
    }

    #[test]
    fn a_preview_spaces_against_the_caret_at_its_anchor() {
        for (before, preview, expected) in [
            ("hello", "world", " world"),
            ("hello ", "world", "world"),
            ("", "world", "world"),
            ("(", "world", "world"),
            ("hello", ", right", ", right"),
            ("你好", "世界", "世界"),
        ] {
            let mut ghost = Ghost::new(RecordingId(1));
            let shown = ghost
                .show(None, Caret::between(before, ""), || placed(10.0), preview)
                .unwrap();
            assert_eq!(
                (shown.text.as_ref(), shown.typed_scalars),
                (expected, 0),
                "before={before:?} preview={preview:?}"
            );
        }
    }

    #[test]
    fn reanchoring_after_typing_keeps_the_leading_space_before_the_preview() {
        let mut ghost = Ghost::new(RecordingId(1));
        let _ = ghost.show(
            backlog("hello", false),
            Caret::default(),
            || placed(10.0),
            "world",
        );
        let typed_out = ghost.follow(&typed("hello"), "world").unwrap();
        assert_eq!(
            (typed_out.text.as_ref(), typed_out.typed_scalars),
            ("hello world", 5)
        );

        let reanchored = ghost
            .show(
                backlog("", false),
                Caret::between("hello", ""),
                || placed(40.0),
                "world again",
            )
            .unwrap();
        assert_eq!(
            (reanchored.text.as_ref(), reanchored.typed_scalars),
            (" world again", 0)
        );
        assert_eq!(reanchored.placement, placed(40.0));
    }
}
