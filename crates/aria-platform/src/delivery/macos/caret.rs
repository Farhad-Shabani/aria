//! The characters beside the caret in the focused field, read through
//! Accessibility so inserted text can be spaced against them.
//!
//! Only a few characters on each side are read, never the field's whole value,
//! and they are never logged. The same read records the field, so streaming
//! can check that typing continues there.

use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::super::{Caret, DeliveryError};
use super::Surface;
use super::element::{self, Confirmation, PopupFocus, Selection};

/// The whole read's budget. Past it, the text goes in without context.
pub(super) const READ_BUDGET: Duration = Duration::from_millis(100);
/// UTF-16 units read before the caret: two characters, or one outside the BMP.
const UNITS_BEFORE: cf::Index = 2;
/// What web views report in place of an embedded object or image.
const OBJECT_REPLACEMENT: char = '\u{FFFC}';
/// The class of xterm.js's hidden input. VS Code and Cursor use xterm.js.
const TERMINAL_INPUT_CLASS: &str = "xterm-helper-textarea";

/// Where typed keys would land in an app: its focused element, when that
/// element takes text.
#[derive(Clone)]
pub(super) struct Focus {
    pub(super) application: arc::R<ax::UiElement>,
    pub(super) element: arc::R<ax::UiElement>,
    pub(super) shown: ShownCaret,
    /// How this focus was read, so a later check reads it the same way.
    pub(super) popup: PopupFocus,
    pub(super) popup_open: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShownCaret {
    Selection(cf::Range),
    Blocked,
    /// xterm.js rewrites its hidden input, so its selection can't confirm typing.
    /// Its frame tracks the cursor but can drift after scrolling or a right-click.
    Element,
    /// The app reports a caret that isn't where keys go. Only focus counts.
    Ignored,
    Unknown,
}

/// Refuses a focus that takes no text: a password field, a control, or
/// anything in a web page or a list short of a text field.
pub(super) fn read_focus(process: u32, deadline: Instant) -> Result<Focus, Refusal> {
    read_focus_on(Surface::Field, process, PopupFocus::Suggestion, deadline)
}

pub(super) fn read_focus_on(
    surface: Surface,
    process: u32,
    popup: PopupFocus,
    deadline: Instant,
) -> Result<Focus, Refusal> {
    use Refusal::{NoText, Unreadable};
    // `prepare` checked this before recording; it may have turned on since.
    if super::secure_input_enabled() {
        return Err(NoText("secure input"));
    }
    let process = i32::try_from(process).map_err(|_| Unreadable("process id out of range"))?;
    let application = ax::UiElement::with_app_pid(process);
    let element::Focused {
        element,
        popup_open,
    } = element::focus_in(&application, popup, deadline)
        .map_err(Unreadable)?
        .ok_or(NoText("nothing has focus"))?;
    let role = element::role(&element, deadline).map_err(Unreadable)?;
    let subrole = element::subrole(&element, deadline).map_err(Unreadable)?;
    let text_field = match kind(&role, subrole.as_deref()) {
        Kind::Never => return Err(NoText("focus takes no text")),
        Kind::Text => true,
        Kind::Other => {
            if element::has_ancestor(&element, &application, takes_keys_only_in_text, deadline)
                .map_err(Unreadable)?
            {
                return Err(NoText("a page or a list takes keys only in a text field"));
            }
            false
        }
    };
    let shown = shown_on(surface, &role, || {
        shown_caret(
            element::shown_selection(&element, deadline).map_err(Unreadable)?,
            text_field,
            || element::dom_classes(&element, deadline),
            || element::can_replace_selection(&element, &application, deadline),
            |range| element::confirm_selection(&element, range, deadline),
        )
    })?;
    let mut focus = Focus {
        application,
        element,
        shown,
        popup,
        popup_open,
    };
    focus.popup_open |= focus.check_focus(deadline)?;
    Ok(focus)
}

impl Focus {
    pub(super) fn selection(&self) -> Option<cf::Range> {
        match self.shown {
            ShownCaret::Selection(selection) => Some(selection),
            ShownCaret::Blocked
            | ShownCaret::Element
            | ShownCaret::Ignored
            | ShownCaret::Unknown => None,
        }
    }

    pub(super) fn needs_clear_selection(&self) -> bool {
        self.shown == ShownCaret::Blocked || self.selection().is_some_and(|range| range.len > 0)
    }

    /// Reads focus again, since an element that lost it still answers for itself.
    /// Returns whether a suggestion is highlighted now, as a popup can open at
    /// any moment.
    pub(super) fn check_focus(&self, deadline: Instant) -> Result<bool, Refusal> {
        let now = element::focus_in(&self.application, self.popup, deadline)
            .map_err(Refusal::Unreadable)?
            .ok_or(Refusal::NoText("nothing has focus"))?;
        if !now.element.equal(&self.element) {
            return Err(Refusal::Changed("focus moved during the read"));
        }
        Ok(now.popup_open)
    }
}

/// Some apps, browsers among them, build their accessibility tree only once a
/// client reads a role; a focus read alone finds no field. Reading the app's role
/// wakes the narrowest mode, which writes nothing to the app.
pub(super) fn wake(process: u32) {
    let Ok(process) = i32::try_from(process) else {
        return;
    };
    let application = ax::UiElement::with_app_pid(process);
    if let Err(reason) = element::role(&application, Instant::now() + READ_BUDGET) {
        tracing::debug!(reason, "the app's accessibility role is unreadable");
    }
}

/// Why keys can't post to the focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Nothing that takes text has focus.
    NoText(&'static str),
    Changed(&'static str),
    Unreadable(&'static str),
}

impl Refusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::NoText(reason) | Self::Changed(reason) | Self::Unreadable(reason) => reason,
        }
    }

    pub(super) fn into_error(self) -> DeliveryError {
        match self {
            Self::NoText(_) => DeliveryError::NoTextField,
            Self::Changed(_) | Self::Unreadable(_) => DeliveryError::FocusUnreadable,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Kind {
    /// Edits text. A selection alone isn't enough: web pages and file lists
    /// report one too.
    Text,
    /// Never takes text, so its keys can only run shortcuts.
    Never,
    /// Anything else. Native documents that hide their text report these.
    Other,
}

fn kind(role: &str, subrole: Option<&str>) -> Kind {
    if subrole == Some("AXSecureTextField") || takes_keys_only_in_text(role) {
        return Kind::Never;
    }
    match role {
        "AXTextField" | "AXTextArea" | "AXComboBox" => Kind::Text,
        "AXButton"
        | "AXCheckBox"
        | "AXRadioButton"
        | "AXPopUpButton"
        | "AXMenuButton"
        | "AXMenuItem"
        | "AXMenu"
        | "AXMenuBar"
        | "AXMenuBarItem"
        | "AXStaticText"
        | "AXImage"
        | "AXLink"
        | "AXDisclosureTriangle"
        | "AXScrollBar"
        | "AXSlider"
        | "AXIncrementor"
        | "AXTabGroup"
        | "AXToolbar"
        | "AXSplitter"
        | "AXDockItem"
        | "AXRadioGroup"
        | "AXColorWell"
        | "AXRow"
        | "AXCell"
        | "AXColumn" => Kind::Never,
        _ => Kind::Other,
    }
}

/// Web content reports its editors as text roles, so any other focus there
/// isn't a text field. The items of a list, outline, table, grid or column
/// browser read typed keys as selection and shortcuts.
fn takes_keys_only_in_text(container: &str) -> bool {
    matches!(
        container,
        "AXWebArea" | "AXList" | "AXOutline" | "AXTable" | "AXGrid" | "AXBrowser"
    )
}

fn shown_on(
    surface: Surface,
    role: &str,
    read: impl FnOnce() -> Result<ShownCaret, Refusal>,
) -> Result<ShownCaret, Refusal> {
    if surface.ignores_caret(role) {
        return Ok(ShownCaret::Ignored);
    }
    read()
}

fn shown_caret(
    selection: Selection,
    text_field: bool,
    classes: impl FnOnce() -> Result<Vec<String>, &'static str>,
    can_replace: impl FnOnce() -> Result<bool, &'static str>,
    confirm: impl FnOnce(cf::Range) -> Result<Confirmation, &'static str>,
) -> Result<ShownCaret, Refusal> {
    use Refusal::Unreadable;
    let range = match selection {
        Selection::Multiple => return Ok(ShownCaret::Blocked),
        Selection::Absent if text_field => return Err(Unreadable("no selection")),
        Selection::Absent => return Ok(ShownCaret::Unknown),
        Selection::Single(range) => range,
    };
    let hidden = text_field
        && classes()
            .map_err(Unreadable)?
            .iter()
            .any(|class| class == TERMINAL_INPUT_CLASS);
    if range.len > 0 && (!text_field || hidden || !can_replace().map_err(Unreadable)?) {
        return Ok(ShownCaret::Blocked);
    }
    match confirm(range).map_err(Unreadable)? {
        Confirmation::Same if hidden => Ok(ShownCaret::Element),
        Confirmation::Same => Ok(ShownCaret::Selection(range)),
        Confirmation::Blocked | Confirmation::Conflicting => Ok(ShownCaret::Blocked),
        Confirmation::Moved => Err(Refusal::Changed("caret moved during the read")),
    }
}

pub(super) fn context(focus: &Focus, deadline: Instant) -> Result<Caret, &'static str> {
    let field = &focus.element;
    let selection = focus.selection().ok_or("no selection marks the caret")?;
    if shows_placeholder(field, deadline)? {
        return Err("placeholder shown");
    }
    let selection_end = selection
        .loc
        .checked_add(selection.len)
        .ok_or("selection out of range")?;

    let before = before_caret(selection.loc);
    let before = if before.len > 0 {
        element::limit(field, deadline)?;
        element::string_for_range(field, before.loc, before.len)
            .ok_or("text before the caret unreadable")?
    } else {
        String::new()
    };
    // One unit decides the rule: half of a pair decodes to nothing, and the
    // emoji or ideograph it belongs to takes no space either way. A read past
    // the field's end fails, which means nothing follows.
    element::limit(field, deadline)?;
    let after = element::string_for_range(field, selection_end, 1).unwrap_or_default();

    if before.contains(OBJECT_REPLACEMENT) || after.contains(OBJECT_REPLACEMENT) {
        return Err("embedded object beside the caret");
    }
    Ok(Caret::between(&before, &after))
}

/// The units spacing reads before a caret at `loc`, never before the
/// field's start.
fn before_caret(loc: cf::Index) -> cf::Range {
    let start = (loc - UNITS_BEFORE).max(0);
    cf::Range {
        loc: start,
        len: loc - start,
    }
}

/// Some web fields report their placeholder as the value of an empty field.
/// A character count equal to the placeholder's length is taken as that case.
fn shows_placeholder(field: &ax::UiElement, deadline: Instant) -> Result<bool, &'static str> {
    element::limit(field, deadline)?;
    let Ok(placeholder) = field.attr_value(ax::attr::placeholder_value()) else {
        return Ok(false);
    };
    let Some(placeholder) = placeholder.try_as_string().filter(|text| !text.is_empty()) else {
        return Ok(false);
    };
    Ok(element::field_length(field, deadline).ok() == Some(placeholder.len() as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ghosttys_screen_ignores_its_caret_highlight_or_failed_read() {
        let reads = [
            Ok(ShownCaret::Selection(cf::Range { loc: 0, len: 0 })),
            Ok(ShownCaret::Blocked),
            Err(Refusal::Unreadable("selection unreadable")),
        ];
        for read in reads {
            for (surface, role, expected) in [
                (Surface::Ghostty, "AXTextArea", Ok(ShownCaret::Ignored)),
                (Surface::Ghostty, "AXTextField", read),
                (Surface::Terminal, "AXTextArea", read),
                (Surface::Paste, "AXTextArea", read),
                (Surface::Field, "AXTextArea", read),
            ] {
                assert_eq!(shown_on(surface, role, || read), expected);
            }
        }
    }

    #[test]
    fn each_role_gets_its_kind() {
        assert_eq!(kind("AXCustomEditor", None), Kind::Other);
        for role in ["AXTextField", "AXTextArea", "AXComboBox"] {
            assert_eq!(kind(role, None), Kind::Text, "{role}");
        }
        for role in [
            "AXWebArea",
            "AXList",
            "AXTable",
            "AXRow",
            "AXLink",
            "AXButton",
        ] {
            assert_eq!(kind(role, None), Kind::Never, "{role}");
        }
        for role in [
            "AXSplitGroup",
            "AXScrollArea",
            "AXGroup",
            "AXLayoutArea",
            "AXWindow",
        ] {
            assert_eq!(kind(role, None), Kind::Other, "{role}");
        }
    }

    #[test]
    fn only_a_page_or_a_list_refuses_what_it_holds() {
        for container in [
            "AXWebArea",
            "AXList",
            "AXOutline",
            "AXTable",
            "AXGrid",
            "AXBrowser",
        ] {
            assert!(takes_keys_only_in_text(container), "{container}");
        }
        // Native documents and spreadsheets sit in these.
        for container in ["AXSplitGroup", "AXScrollArea", "AXWindow"] {
            assert!(!takes_keys_only_in_text(container), "{container}");
        }
    }

    #[test]
    fn spacing_never_reads_before_the_fields_start() {
        let read = |loc| {
            let range = before_caret(loc);
            (range.loc, range.len)
        };

        assert_eq!(read(0), (0, 0));
        assert_eq!(read(1), (0, 1));
        assert_eq!(read(6), (4, 2));
    }

    #[test]
    fn shown_caret_verifies_selections_web_terminals_and_read_failures() {
        let bare = Selection::Single(cf::Range { loc: 6, len: 0 });
        let chosen = Selection::Single(cf::Range { loc: 6, len: 3 });
        let stable = Ok(Confirmation::Same);
        let run = |selection, text_field, hidden, writable, confirmation| {
            shown_caret(
                selection,
                text_field,
                || {
                    if hidden {
                        Ok(vec!["xterm-helper-textarea".into()])
                    } else {
                        Ok(Vec::new())
                    }
                },
                || writable,
                |_| confirmation,
            )
        };

        assert_eq!(
            run(bare, true, true, Ok(true), stable),
            Ok(ShownCaret::Element)
        );
        assert_eq!(
            run(chosen, true, true, Ok(true), stable),
            Ok(ShownCaret::Blocked)
        );
        for text_field in [true, false] {
            assert_eq!(
                run(Selection::Multiple, text_field, false, Ok(true), stable),
                Ok(ShownCaret::Blocked)
            );
        }
        assert_eq!(
            run(Selection::Absent, false, false, Ok(true), stable),
            Ok(ShownCaret::Unknown)
        );
        assert!(matches!(
            run(Selection::Absent, true, false, Ok(true), stable),
            Err(Refusal::Unreadable(_))
        ));
        assert_eq!(
            run(chosen, false, false, Ok(true), stable),
            Ok(ShownCaret::Blocked)
        );
        assert_eq!(
            run(chosen, true, false, Ok(true), stable),
            Ok(ShownCaret::Selection(cf::Range { loc: 6, len: 3 }))
        );
        for blocked in [
            run(chosen, true, false, Ok(false), stable),
            run(chosen, true, false, Ok(true), Ok(Confirmation::Blocked)),
            run(chosen, true, false, Ok(true), Ok(Confirmation::Conflicting)),
        ] {
            assert_eq!(blocked, Ok(ShownCaret::Blocked));
        }
        assert_eq!(
            run(bare, true, false, Ok(true), Ok(Confirmation::Moved)),
            Err(Refusal::Changed("caret moved during the read"))
        );
        for failed in [
            run(chosen, true, false, Err("no answer"), stable),
            run(chosen, true, false, Ok(true), Err("no answer")),
        ] {
            assert_eq!(failed, Err(Refusal::Unreadable("no answer")));
        }
    }

    #[test]
    fn a_password_field_takes_no_typed_keys() {
        assert_eq!(kind("AXTextField", Some("AXSecureTextField")), Kind::Never);
        assert_eq!(kind("AXTextField", Some("AXSearchField")), Kind::Text);
    }
}
