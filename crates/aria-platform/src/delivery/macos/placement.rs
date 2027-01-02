//! Where the caret sits on screen, so the Mac app can draw the words not yet
//! typed beside it. Reads geometry and characters at the line start and
//! caret, and logs neither.

use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::element;
use crate::delivery::{Font, LineStart, Placement, Rect};

/// Past it, no ghost shows until the next preview.
pub(super) const READ_BUDGET: Duration = Duration::from_millis(50);
/// How far a zero-width caret may stray from the previous character's edge.
/// Some apps report one far from where the caret blinks.
const CARET_DRIFT: f64 = 24.0;
/// How far outside the field a caret may sit before it counts as bogus.
const FIELD_MARGIN: f64 = 20.0;
/// Caret heights at or past these come from apps that report placeholders.
const MIN_CARET_HEIGHT: f64 = 2.0;
const MAX_CARET_HEIGHT: f64 = 200.0;
const MAX_FONT_TO_CARET: f64 = 1.25;
// Larger line-height jumps across a line break signal a style change (e.g. heading to body).
const LINE_HEIGHT_TOLERANCE: f64 = 2.0;

pub(super) fn read(
    field: &ax::UiElement,
    caret: cf::Index,
    deadline: Instant,
) -> Option<Placement> {
    measure(field, caret, deadline, |caret_rect, field_rect, info| {
        let before_font = info
            .before
            .and_then(font_of)
            .filter(|font| fits_caret(font, caret_rect.height));
        let at_caret_font =
            if matches!(info.preceding, Preceding::LineBreak { .. }) || before_font.is_none() {
                attributed(field, caret, deadline)
                    .as_deref()
                    .and_then(attributes::attr_string)
                    .and_then(font_of)
            } else {
                None
            };
        let font = choose_font(
            before_font,
            at_caret_font,
            info.preceding,
            caret_rect.height,
        );
        let line = field_rect.map(|frame| {
            if caret == 0 || matches!(info.preceding, Preceding::LineBreak { .. }) {
                return Line::empty(frame, caret_rect);
            }
            read_line(field, caret, caret_rect, info, frame, deadline).unwrap_or(Line {
                end: caret_rect,
                field: frame,
                start: None,
            })
        });
        Placement {
            caret: line.map_or(caret_rect, |line| line.end),
            field: line.map(|line| line.field),
            font,
            line_start: line.and_then(|line| line.start),
        }
    })
}

pub(super) fn caret(field: &ax::UiElement, offset: cf::Index, deadline: Instant) -> Option<Rect> {
    measure(field, offset, deadline, |caret, _, _| caret)
}

pub(super) fn element_caret(field: &ax::UiElement, deadline: Instant) -> Option<Rect> {
    frame(field, deadline).filter(plausible)
}

#[derive(Clone, Copy)]
enum Preceding {
    Text,
    LineBreak { height: Option<f64> },
}

struct Measured<'a> {
    before: Option<&'a cf::AttrString>,
    preceding: Preceding,
    previous: Option<Previous>,
}

fn measure<T>(
    field: &ax::UiElement,
    caret: cf::Index,
    deadline: Instant,
    measured: impl FnOnce(Rect, Option<Rect>, Measured<'_>) -> T,
) -> Option<T> {
    let frame = frame(field, deadline);
    let at_caret = match (caret, bounds(field, caret, 0, deadline), frame) {
        (0, Some(rect), Some(frame)) => Some(first_caret(rect, frame, || {
            element::field_length(field, deadline) == Ok(0)
        })),
        (_, reported, _) => reported,
    };
    let before = (caret > 0)
        .then(|| attributed(field, caret - 1, deadline))
        .flatten();
    let before = before.as_deref().and_then(attributes::attr_string);
    let before_breaks_line = before.is_some_and(breaks_line);
    let previous = (caret > 0)
        .then(|| bounds(field, caret - 1, 1, deadline))
        .flatten()
        .map(|rect| {
            if before_breaks_line {
                Previous::LineBreak {
                    rect,
                    before: bounds(field, caret - 1, 0, deadline),
                }
            } else if before.is_some_and(reads_right_to_left) {
                Previous::RightToLeft(rect)
            } else {
                Previous::Character(rect)
            }
        });
    let preceding = if before_breaks_line {
        let height = match previous {
            Some(Previous::LineBreak { rect, .. }) if plausible(&rect) => Some(rect.height),
            _ => None,
        };
        Preceding::LineBreak { height }
    } else {
        Preceding::Text
    };
    let caret_rect = choose_caret(at_caret, previous, frame)?;
    let info = Measured {
        before,
        preceding,
        previous,
    };
    Some(measured(caret_rect, frame, info))
}

/// The character before the caret, as the app measures it.
#[derive(Clone, Copy)]
enum Previous {
    Character(Rect),
    /// The caret after it sits at its left edge.
    RightToLeft(Rect),
    /// Its rectangle can run to the end of its line, so its right edge is no
    /// caret.
    LineBreak {
        rect: Rect,
        before: Option<Rect>,
    },
}

/// Picks the caret rectangle from the zero-width one and the previous
/// character, or `None` when neither is believable or the pick falls outside
/// the field.
fn choose_caret(
    at_caret: Option<Rect>,
    previous: Option<Previous>,
    field: Option<Rect>,
) -> Option<Rect> {
    let at_caret = at_caret.filter(plausible);
    let chosen = match previous {
        Some(Previous::LineBreak { rect, before }) if plausible(&rect) => {
            next_line(at_caret?, rect, before)
        }
        Some(previous @ (Previous::Character(character) | Previous::RightToLeft(character)))
            if plausible(&character) =>
        {
            let edge = Rect {
                x: match previous {
                    Previous::RightToLeft(_) => character.x,
                    _ => character.x + character.width,
                },
                width: 0.0,
                ..character
            };
            match at_caret {
                Some(at_caret) if near(at_caret, edge) || below(at_caret, edge) => at_caret,
                _ => edge,
            }
        }
        _ => at_caret?,
    };
    let Some(field) = field else {
        return Some(chosen);
    };
    in_field(chosen, field)
}

fn plausible(rect: &Rect) -> bool {
    rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.height > MIN_CARET_HEIGHT
        && rect.height < MAX_CARET_HEIGHT
        && rect.width >= 0.0
}

fn plausible_field(rect: &Rect) -> bool {
    rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width > 0.0
        && rect.height > 0.0
}

fn fits_caret(font: &Font, caret_height: f64) -> bool {
    font.size.is_finite() && font.size > 0.0 && font.size <= caret_height * MAX_FONT_TO_CARET
}

fn choose_font(
    before: Option<Font>,
    at_caret: Option<Font>,
    preceding: Preceding,
    caret_height: f64,
) -> Option<Font> {
    let before = before.filter(|font| fits_caret(font, caret_height));
    let at_caret = at_caret.filter(|font| fits_caret(font, caret_height));
    match preceding {
        Preceding::LineBreak { height } => {
            if at_caret.is_some() {
                return at_caret;
            }
            height
                .is_some_and(|break_height| {
                    (break_height - caret_height).abs() <= LINE_HEIGHT_TOLERANCE
                })
                .then_some(before)
                .flatten()
        }
        Preceding::Text => before.or(at_caret),
    }
}

fn line_range_for_caret(range: cf::Range, caret: cf::Index) -> Option<(cf::Index, cf::Index)> {
    if range.loc < 0 || range.len < 0 || range.loc > caret {
        return None;
    }
    let end = range.loc.checked_add(range.len)?;
    if caret > end {
        return None;
    }
    Some((range.loc, caret - range.loc))
}

fn same_line(first: Rect, caret: Rect) -> bool {
    let first_mid = first.y + first.height / 2.0;
    let caret_mid = caret.y + caret.height / 2.0;
    (first_mid - caret_mid).abs() < first.height.max(caret.height) / 2.0
}

/// The line being typed on: where the next words go, and the part of the field
/// its text wraps in.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Line {
    end: Rect,
    field: Rect,
    start: Option<LineStart>,
}

impl Line {
    /// A field that starts Hebrew and Arabic at its right can still show the
    /// caret of an empty line at its left, so only a caret at the right tells.
    fn empty(field: Rect, caret: Rect) -> Self {
        let (before, after) = (caret.x - field.x, field.x + field.width - caret.x);
        if after < before / 3.0 {
            return Self {
                end: caret,
                field: trim_right(field, caret.x),
                start: Some(LineStart::Right),
            };
        }
        // Trimming a centered field would make its caret look left-aligned.
        let field = if before < after / 3.0 {
            trim_left(field, caret.x, caret.x)
        } else {
            field
        };
        Self {
            end: caret,
            field,
            start: None,
        }
    }

    fn from_text(
        field: Rect,
        caret: Rect,
        opens_right_to_left: bool,
        info: Measured<'_>,
        len: cf::Index,
        bounds: impl Fn(cf::Index) -> Option<Rect>,
    ) -> Option<Self> {
        if opens_right_to_left || info.before.is_some_and(reads_right_to_left) {
            return Self::with_right_to_left(field, bounds(len)?, opens_right_to_left);
        }
        let first = bounds(1)?;
        // Quotes can hide the script at both ends. Their order on screen still
        // tells us which way the line reads.
        if len > 1
            && let Some(Previous::Character(last)) = info.previous
            && plausible(&last)
            && same_line(last, caret)
            && first.x > last.x
        {
            return Self::with_right_to_left(field, bounds(len)?, true);
        }
        Some(Self {
            end: caret,
            field: trim_left(field, first.x, caret.x),
            start: Some(LineStart::Left),
        })
    }

    /// `text` runs from the line's start to the caret, and holds Hebrew or
    /// Arabic. The caret can sit inside it, where new words don't go: they go
    /// past the end that faces away from the line's start.
    fn with_right_to_left(field: Rect, text: Rect, opens_right_to_left: bool) -> Option<Self> {
        let right = text.x + text.width;
        let (before, after) = (text.x - field.x, field.x + field.width - right);
        // A full line nearly touches both sides, so its first letter decides.
        let lean = if opens_right_to_left {
            text.height
        } else {
            -text.height
        };
        let (x, wrap, start) = if after <= before + lean {
            (text.x, trim_right(field, right), LineStart::Right)
        } else {
            (right, trim_left(field, text.x, right), LineStart::Left)
        };
        let end = Rect {
            x,
            width: 0.0,
            ..text
        };
        Some(Self {
            end: in_field(end, field)?,
            field: wrap,
            start: Some(start),
        })
    }
}

fn trim_right(field: Rect, line_right: f64) -> Rect {
    if line_right.is_finite() && line_right > field.x && line_right < field.x + field.width {
        Rect {
            width: line_right - field.x,
            ..field
        }
    } else {
        field
    }
}

fn trim_left(field: Rect, line_left: f64, caret_x: f64) -> Rect {
    let right = field.x + field.width;
    if line_left.is_finite() && line_left > field.x && line_left <= caret_x && line_left < right {
        Rect {
            x: line_left,
            width: right - line_left,
            ..field
        }
    } else {
        field
    }
}

fn near(at_caret: Rect, edge: Rect) -> bool {
    (at_caret.x - edge.x).abs() <= CARET_DRIFT && (at_caret.y - edge.y).abs() < edge.height / 2.0
}

fn next_line(at_caret: Rect, line_break: Rect, before: Option<Rect>) -> Rect {
    // AppKit can put zero-length ranges one caret height above their line.
    // Moving to the bottom of the break would lose paragraph spacing.
    if at_caret.width == 0.0
        && let Some(before) = before.filter(plausible)
        && before.width == 0.0
        && (before.y + before.height - line_break.y).abs() <= 1.0
    {
        return Rect {
            y: at_caret.y + at_caret.height,
            ..at_caret
        };
    }
    if below(at_caret, line_break) {
        return at_caret;
    }
    Rect {
        y: line_break.y + line_break.height,
        ..at_caret
    }
}

/// A caret on a later line than the previous character follows a line break.
fn below(at_caret: Rect, edge: Rect) -> bool {
    at_caret.y >= edge.y + edge.height / 2.0
}

// In an empty field, AppKit can report the caret's bottom at the top of the text.
// In a nonempty field, scrolling can cause the same offset.
fn first_caret(caret: Rect, field: Rect, empty: impl FnOnce() -> bool) -> Rect {
    let top = caret.y + caret.height;
    if caret.width == 0.0
        && caret.y + caret.height / 2.0 < field.y
        && top > field.y
        && top + caret.height <= field.y + field.height
        && empty()
    {
        return Rect { y: top, ..caret };
    }
    caret
}

fn in_field(caret: Rect, field: Rect) -> Option<Rect> {
    inside(caret, field).then(|| Rect {
        y: caret.y.max(field.y),
        ..caret
    })
}

fn inside(rect: Rect, field: Rect) -> bool {
    rect.x >= field.x - FIELD_MARGIN
        && rect.x <= field.x + field.width + FIELD_MARGIN
        && rect.y >= field.y - FIELD_MARGIN
        && rect.y + rect.height <= field.y + field.height + FIELD_MARGIN
}

fn frame(field: &ax::UiElement, deadline: Instant) -> Option<Rect> {
    element::limit(field, deadline).ok()?;
    field
        .frame()
        .ok()?
        .cg_rect()
        .map(rect)
        .filter(plausible_field)
}

fn read_line(
    field: &ax::UiElement,
    caret: cf::Index,
    caret_rect: Rect,
    info: Measured<'_>,
    frame: Rect,
    deadline: Instant,
) -> Option<Line> {
    element::limit(field, deadline).ok()?;
    let index = cf::Number::from_i64(caret as i64);
    let line = element::parameterized(field, ax::param_attr::line_for_index(), &index)?;
    let line_number = line.try_as_number()?.to_i64()?;
    if line_number < 0 {
        return None;
    }
    element::limit(field, deadline).ok()?;
    let line_param = cf::Number::from_i64(line_number);
    let range_value = element::parameterized(field, ax::param_attr::range_for_line(), &line_param)?;
    let range = element::ax_value(&range_value)?.cf_range()?;
    let (loc, len) = line_range_for_caret(range, caret)?;
    if loc == caret {
        return Some(Line::empty(frame, caret_rect));
    }
    let on_line = |len| {
        bounds(field, loc, len, deadline)
            .filter(|rect| plausible(rect) && same_line(*rect, caret_rect))
    };
    let opens_right_to_left = attributed(field, loc, deadline)
        .as_deref()
        .and_then(attributes::attr_string)
        .is_some_and(reads_right_to_left);
    Line::from_text(frame, caret_rect, opens_right_to_left, info, len, on_line)
}

fn bounds(
    field: &ax::UiElement,
    loc: cf::Index,
    len: cf::Index,
    deadline: Instant,
) -> Option<Rect> {
    element::limit(field, deadline).ok()?;
    let range = ax::Value::with_cf_range(&cf::Range { loc, len });
    let value = element::parameterized(field, ax::param_attr::bounds_for_range(), &range)?;
    element::ax_value(&value)?.cg_rect().map(rect)
}

/// The character at `loc`, with its attributes.
fn attributed(
    field: &ax::UiElement,
    loc: cf::Index,
    deadline: Instant,
) -> Option<arc::R<cf::Type>> {
    element::limit(field, deadline).ok()?;
    let range = ax::Value::with_cf_range(&cf::Range { loc, len: 1 });
    element::parameterized(field, ax::param_attr::attr_string_for_range(), &range)
}

fn breaks_line(character: &cf::AttrString) -> bool {
    let string = character.string();
    !string.is_empty() && matches!(string.character_at_index(0), 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// Whether the character belongs to Hebrew or Arabic, presentation forms
/// included.
fn reads_right_to_left(character: &cf::AttrString) -> bool {
    let string = character.string();
    !string.is_empty()
        && matches!(
            string.character_at_index(0),
            0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF
        )
}

/// Another process's font arrives as an `AXFont` dictionary, never a font
/// object.
fn font_of(string: &cf::AttrString) -> Option<Font> {
    let font = attributes::font(string)?;
    let name = font
        .value(cf::str!(c"AXFontName"))?
        .try_as_string()?
        .to_string();
    let size = font
        .value(cf::str!(c"AXFontSize"))?
        .try_as_number()?
        .to_f64()?;
    Some(Font { name, size })
}

fn rect(rect: cidre::cg::Rect) -> Rect {
    Rect {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    }
}

/// Reads the `AXFont` attribute from an attributed string, which cidre 0.28
/// does not wrap.
#[allow(
    unsafe_code,
    reason = "checked CF casts and one CoreFoundation getter; the invariants \
              live on the SAFETY comments"
)]
mod attributes {
    use cidre::cf;

    pub(super) fn attr_string(value: &cf::Type) -> Option<&cf::AttrString> {
        if value.get_type_id() != cf::AttrString::type_id() {
            return None;
        }
        // SAFETY: the type ID identifies a CFAttributedString, and the borrow
        // retains its owner.
        Some(unsafe { &*std::ptr::from_ref(value).cast::<cf::AttrString>() })
    }

    pub(super) fn font(string: &cf::AttrString) -> Option<&cf::Dictionary> {
        if string.is_empty() {
            return None;
        }
        // SAFETY: index 0 is inside a nonempty string, the name is a live
        // CFString, and a null range pointer asks for no range. The result
        // follows the Get rule, so it borrows from `string`.
        let font = unsafe {
            CFAttributedStringGetAttribute(string, 0, cf::str!(c"AXFont"), std::ptr::null_mut())
        }?;
        if font.get_type_id() != cf::Dictionary::type_id() {
            return None;
        }
        // SAFETY: the type ID identifies a CFDictionary owned by `string`.
        Some(unsafe { &*std::ptr::from_ref(font).cast::<cf::Dictionary>() })
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C-unwind" {
        fn CFAttributedStringGetAttribute<'a>(
            string: &'a cf::AttrString,
            loc: cf::Index,
            name: &cf::String,
            effective_range: *mut cf::Range,
        ) -> Option<&'a cf::Type>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn the_font_comes_from_the_ax_font_attribute() {
        let name = cf::String::from_str("Helvetica");
        let size = cf::Number::from_f64(13.0);
        let font = cf::Dictionary::with_keys_values(
            &[cf::str!(c"AXFontName"), cf::str!(c"AXFontSize")],
            &[&name, &size],
        )
        .unwrap();
        let attributes =
            cf::Dictionary::with_keys_values(&[cf::str!(c"AXFont")], &[&font]).unwrap();
        let string = cf::AttrString::with_attrs(&cf::String::from_str("a"), &attributes);

        assert_eq!(
            font_of(&string),
            Some(Font {
                name: "Helvetica".to_owned(),
                size: 13.0
            })
        );
        assert_eq!(
            font_of(&cf::AttrString::new(&cf::String::from_str("a"))),
            None
        );
    }

    #[test]
    fn line_breaks_are_told_apart_from_text() {
        for line_break in ["\n", "\r", "\u{2028}", "\u{2029}"] {
            assert!(breaks_line(&cf::AttrString::new(&cf::String::from_str(
                line_break
            ))));
        }
        assert!(!breaks_line(&cf::AttrString::new(&cf::String::from_str(
            "a"
        ))));
    }

    #[test]
    fn a_zero_width_caret_near_the_previous_character_wins() {
        let at_caret = rect(110.0, 50.0, 0.0, 16.0);
        let previous = rect(100.0, 50.0, 8.0, 16.0);
        assert_eq!(
            choose_caret(Some(at_caret), Some(Previous::Character(previous)), None),
            Some(at_caret)
        );
    }

    #[test]
    fn a_stray_zero_width_caret_falls_back_to_the_previous_edge() {
        let stray = rect(400.0, 50.0, 0.0, 16.0);
        let previous = rect(100.0, 50.0, 8.0, 16.0);
        assert_eq!(
            choose_caret(Some(stray), Some(Previous::Character(previous)), None),
            Some(rect(108.0, 50.0, 0.0, 16.0))
        );
    }

    #[test]
    fn a_caret_after_a_right_to_left_character_sits_at_its_left() {
        let stray = rect(400.0, 50.0, 0.0, 16.0);
        let previous = Previous::RightToLeft(rect(100.0, 50.0, 40.0, 16.0));
        assert_eq!(
            choose_caret(Some(stray), Some(previous), None),
            Some(rect(100.0, 50.0, 0.0, 16.0))
        );
    }

    #[test]
    fn a_caret_after_a_line_break_keeps_its_own_line() {
        let next_line = rect(20.0, 70.0, 0.0, 16.0);
        let previous = rect(300.0, 50.0, 8.0, 16.0);
        assert_eq!(
            choose_caret(Some(next_line), Some(Previous::Character(previous)), None),
            Some(next_line)
        );
    }

    #[test]
    fn a_caret_after_a_line_break_starts_the_next_line() {
        // Notes' own numbers: the caret comes back on the break's line.
        let line_break = Previous::LineBreak {
            rect: rect(1006.0, 185.0, 330.0, 16.0),
            before: None,
        };
        let reported = rect(680.0, 186.0, 0.0, 16.0);
        assert_eq!(
            choose_caret(Some(reported), Some(line_break), None),
            Some(rect(680.0, 201.0, 0.0, 16.0))
        );
        let already_below = rect(680.0, 201.0, 0.0, 16.0);
        assert_eq!(
            choose_caret(Some(already_below), Some(line_break), None),
            Some(already_below)
        );
        assert_eq!(choose_caret(None, Some(line_break), None), None);
    }

    #[test]
    fn paragraph_spacing_and_changes_in_font_size_survive_a_line_break() {
        for (before_y, break_y, break_height, reported_y, expected_y) in [
            (-18.0, 8.0, 26.0, 27.0, 44.0),
            (27.0, 44.0, 17.0, 54.0, 71.0),
            (8.0, 8.0, 17.0, 39.0, 39.0),
        ] {
            let previous = Previous::LineBreak {
                rect: rect(36.0, break_y, 300.0, break_height),
                before: Some(rect(36.0, before_y, 0.0, break_height)),
            };
            let reported = rect(13.0, reported_y, 0.0, 17.0);
            assert_eq!(
                choose_caret(Some(reported), Some(previous), None),
                Some(rect(13.0, expected_y, 0.0, 17.0))
            );
        }
    }

    #[test]
    fn empty_or_giant_rects_are_not_carets() {
        let empty = rect(0.0, 900.0, 0.0, 0.0);
        let giant = rect(10.0, 10.0, 0.0, 400.0);
        assert_eq!(
            choose_caret(Some(rect(10.0, 10.0, 0.0, 2.0)), None, None),
            None
        );
        assert_eq!(choose_caret(Some(empty), None, None), None);
        assert_eq!(
            choose_caret(Some(giant), Some(Previous::Character(empty)), None),
            None
        );
    }

    #[test]
    fn a_caret_above_its_field_drops_to_the_first_line() {
        // TextEdit's own numbers for an empty document.
        let field = rect(181.0, 133.0, 656.0, 384.0);
        let reported = rect(191.0, 120.0, 0.0, 13.0);
        assert_eq!(
            choose_caret(Some(reported), None, Some(field)),
            Some(rect(191.0, 133.0, 0.0, 13.0))
        );
    }

    #[test]
    fn an_empty_field_keeps_its_top_inset_when_the_first_letter_lands() {
        let field = rect(126.0, 496.0, 1025.0, 32.0);
        let reported = rect(126.0, 484.0, 0.0, 17.0);
        let empty = first_caret(reported, field, || true);
        let letter = rect(126.0, 501.0, 9.0, 17.0);
        let typed = choose_caret(
            Some(rect(135.0, 484.0, 0.0, 17.0)),
            Some(Previous::Character(letter)),
            Some(field),
        )
        .unwrap();
        assert_eq!(empty, rect(126.0, typed.y, 0.0, typed.height));
    }

    #[test]
    fn scrolling_or_clipping_is_not_an_empty_line_above_the_field() {
        let field = rect(126.0, 496.0, 1025.0, 32.0);
        let scrolled = rect(126.0, 484.0, 0.0, 17.0);
        assert_eq!(first_caret(scrolled, field, || false), scrolled);
        for caret in [
            rect(126.0, 495.0, 0.0, 17.0),
            rect(126.0, 484.0, 2.0, 17.0),
            rect(126.0, 480.0, 0.0, 25.0),
            rect(126.0, 501.0, 0.0, 17.0),
        ] {
            assert_eq!(first_caret(caret, field, || unreachable!()), caret);
        }
    }

    #[test]
    fn a_caret_outside_its_field_is_rejected() {
        let field = rect(0.0, 0.0, 200.0, 100.0);
        assert_eq!(
            choose_caret(Some(rect(500.0, 10.0, 0.0, 16.0)), None, Some(field)),
            None
        );
        let inside_field = rect(150.0, 10.0, 0.0, 16.0);
        assert_eq!(
            choose_caret(Some(inside_field), None, Some(field)),
            Some(inside_field)
        );
    }

    #[test]
    fn field_frames_must_have_positive_finite_dimensions() {
        assert!(plausible_field(&rect(10.0, 20.0, 200.0, 40.0)));
        for bogus in [
            rect(10.0, 20.0, 0.0, 40.0),
            rect(10.0, 20.0, 200.0, 0.0),
            rect(f64::NAN, 20.0, 200.0, 40.0),
        ] {
            assert!(!plausible_field(&bogus), "{bogus:?}");
        }
    }

    #[test]
    fn line_break_font_drops_a_different_heading_style_and_bol_uses_caret_font() {
        let title = Font {
            name: "Helvetica-Bold".to_owned(),
            size: 22.0,
        };
        let body = Font {
            name: "Helvetica".to_owned(),
            size: 13.0,
        };
        assert_eq!(
            choose_font(None, Some(body.clone()), Preceding::Text, 17.0),
            Some(body.clone())
        );
        assert_eq!(
            choose_font(
                Some(title.clone()),
                Some(body.clone()),
                Preceding::Text,
                16.0
            ),
            Some(body.clone())
        );
        assert_eq!(
            choose_font(
                Some(title.clone()),
                None,
                Preceding::LineBreak { height: Some(26.0) },
                17.0
            ),
            None
        );
        assert_eq!(
            choose_font(
                Some(body.clone()),
                None,
                Preceding::LineBreak { height: None },
                17.0
            ),
            None
        );
        assert_eq!(
            choose_font(
                Some(title),
                Some(body.clone()),
                Preceding::LineBreak { height: Some(26.0) },
                17.0
            ),
            Some(body.clone())
        );
        assert_eq!(
            choose_font(
                Some(body.clone()),
                None,
                Preceding::LineBreak { height: Some(17.0) },
                17.0
            ),
            Some(body)
        );
    }

    #[test]
    fn line_start_rejects_out_of_range_or_other_line_measurements() {
        assert_eq!(
            line_range_for_caret(cf::Range { loc: 10, len: 5 }, 12),
            Some((10, 2))
        );
        assert_eq!(
            line_range_for_caret(cf::Range { loc: 10, len: 0 }, 10),
            Some((10, 0))
        );
        for bad in [
            cf::Range { loc: -1, len: 5 },
            cf::Range { loc: 10, len: -1 },
            cf::Range { loc: 15, len: 5 },
            cf::Range { loc: 0, len: 5 },
            cf::Range {
                loc: cf::Index::MAX,
                len: 1,
            },
        ] {
            assert_eq!(line_range_for_caret(bad, 12), None, "{bad:?}");
        }

        let caret = rect(200.0, 70.0, 0.0, 16.0);
        assert!(same_line(rect(120.0, 70.0, 8.0, 16.0), caret));
        assert!(!same_line(rect(120.0, 50.0, 8.0, 16.0), caret));
    }

    #[test]
    fn words_go_past_the_end_of_a_line_that_holds_right_to_left_text() {
        // Measured in AppKit and WebKit fields, 420 points wide.
        let field = rect(0.0, 50.0, 420.0, 200.0);
        for (left, right, opens_right_to_left, end, field_left, start) in [
            // Full lines start on the side their first letter uses.
            (3.0, 415.0, true, 3.0, 0.0, LineStart::Right),
            (5.0, 416.0, false, 416.0, 5.0, LineStart::Left),
            // Older text views keep a short Persian line at the left.
            (5.0, 69.0, true, 69.0, 5.0, LineStart::Left),
        ] {
            let text = rect(left, 50.0, right - left, 16.0);
            let line = Line::with_right_to_left(field, text, opens_right_to_left).unwrap();
            assert_eq!(line.end, rect(end, 50.0, 0.0, 16.0));
            assert_eq!(line.field, rect(field_left, 50.0, 415.0, 200.0));
            assert_eq!(line.start, Some(start));
        }
    }

    #[test]
    fn a_quoted_persian_line_runs_left_even_when_neither_quote_has_a_direction() {
        let field = rect(0.0, 50.0, 420.0, 200.0);
        let caret = rect(358.0, 50.0, 0.0, 16.0);
        let quote = cf::AttrString::new(&cf::String::from_str("»"));
        let info = Measured {
            before: Some(&quote),
            preceding: Preceding::Text,
            previous: Some(Previous::Character(rect(351.0, 50.0, 7.0, 16.0))),
        };
        let line = Line::from_text(field, caret, false, info, 6, |len| match len {
            1 => Some(rect(408.0, 50.0, 7.0, 16.0)),
            6 => Some(rect(351.0, 50.0, 64.0, 16.0)),
            _ => unreachable!(),
        })
        .unwrap();
        assert_eq!(line.start, Some(LineStart::Right));
        assert_eq!(line.end, rect(351.0, 50.0, 0.0, 16.0));
    }

    #[test]
    fn a_measured_line_end_obeys_the_same_field_limits_as_the_caret() {
        let field = rect(0.0, 50.0, 420.0, 200.0);
        let clipped = rect(351.0, 46.0, 64.0, 16.0);
        let line = Line::with_right_to_left(field, clipped, true).unwrap();
        assert_eq!(line.end, rect(351.0, 50.0, 0.0, 16.0));
        let scrolled = rect(-80.0, 50.0, 580.0, 16.0);
        assert_eq!(Line::with_right_to_left(field, scrolled, true), None);
    }

    #[test]
    fn an_empty_line_starts_at_the_right_only_when_its_caret_does() {
        let field = rect(0.0, 50.0, 420.0, 200.0);
        for (x, left, width, start) in [
            (5.0, 5.0, 415.0, None),
            (105.0, 0.0, 420.0, None),
            (210.0, 0.0, 420.0, None),
            (315.0, 0.0, 420.0, None),
            (415.0, 0.0, 415.0, Some(LineStart::Right)),
        ] {
            let caret = rect(x, 50.0, 0.0, 16.0);
            let expected = Line {
                end: caret,
                field: rect(left, 50.0, width, 200.0),
                start,
            };
            assert_eq!(Line::empty(field, caret), expected);
        }
    }

    #[test]
    fn field_left_edge_trims_to_the_lines_start_only_within_the_field() {
        let field = rect(100.0, 50.0, 400.0, 200.0);
        assert_eq!(
            trim_left(field, 120.0, 240.0),
            rect(120.0, 50.0, 380.0, 200.0)
        );
        assert_eq!(
            trim_left(field, 120.0, 120.0),
            rect(120.0, 50.0, 380.0, 200.0)
        );
        assert_eq!(trim_left(field, 95.0, 120.0), field);
        assert_eq!(trim_left(field, 260.0, 240.0), field);
    }
}
