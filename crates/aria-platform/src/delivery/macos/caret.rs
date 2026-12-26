//! The characters beside the caret in the focused field, read through
//! Accessibility so inserted text can be spaced against them.
//!
//! Only a few characters on each side are read, never the field's whole value,
//! and they are never logged. The same read records the field, so streaming
//! can check that typing continues there.

use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::super::{Caret, DeliveryError};
use super::element::{self, Confirmation, Selection};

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
pub(super) struct Focus {
    pub(super) application: arc::R<ax::UiElement>,
    pub(super) element: arc::R<ax::UiElement>,
    pub(super) shown: ShownCaret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShownCaret {
    Selection(cf::Range),
    Blocked,
    /// xterm.js rewrites its hidden input, so its selection can't confirm typing.
    /// Its frame tracks the cursor but can drift after scrolling or a right-click.
    Element,
    Unknown,
}

/// Refuses a focus that takes no text: a password field, a control, or
/// anything in a web page or a list short of a text field.
pub(super) fn read_focus(process: u32, deadline: Instant) -> Result<Focus, Refusal> {
    use Refusal::{NoText, Unreadable};
    // `prepare` checked this before recording; it may have turned on since.
    if super::secure_input_enabled() {
        return Err(NoText("secure input"));
    }
    let process = i32::try_from(process).map_err(|_| Unreadable("process id out of range"))?;
    let application = ax::UiElement::with_app_pid(process);
    let element = element::focus_of(&application, deadline)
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
    let shown = shown_caret(
        element::shown_selection(&element, deadline).map_err(Unreadable)?,
        text_field,
        || element::dom_classes(&element, deadline),
        || element::can_replace_selection(&element, &application, deadline),
        |range| element::confirm_selection(&element, range, deadline),
    )?;
    let focus = Focus {
        application,
        element,
        shown,
    };
    focus.check_focus(deadline)?;
    Ok(focus)
}

impl Focus {
    pub(super) fn selection(&self) -> Option<cf::Range> {
        match self.shown {
            ShownCaret::Selection(selection) => Some(selection),
            ShownCaret::Blocked | ShownCaret::Element | ShownCaret::Unknown => None,
        }
    }

    pub(super) fn needs_clear_selection(&self) -> bool {
        self.shown == ShownCaret::Blocked || self.selection().is_some_and(|range| range.len > 0)
    }

    // An element that lost focus still answers for itself.
    pub(super) fn check_focus(&self, deadline: Instant) -> Result<(), Refusal> {
        let now = element::focus_of(&self.application, deadline)
            .map_err(Refusal::Unreadable)?
            .ok_or(Refusal::NoText("nothing has focus"))?;
        if !now.equal(&self.element) {
            return Err(Refusal::Changed("focus moved during the read"));
        }
        Ok(())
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

/// Web content reports its editors as text roles, so any other focus there is
/// the page. The items of a list, outline, table, grid or column browser read
/// typed keys as selection and shortcuts.
fn takes_keys_only_in_text(container: &str) -> bool {
    matches!(
        container,
        "AXWebArea" | "AXList" | "AXOutline" | "AXTable" | "AXGrid" | "AXBrowser"
    )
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
    fn a_web_terminal_exposes_a_position_only_without_a_selection() {
        let shown = |len| {
            shown_caret(
                Selection::Single(cf::Range { loc: 6, len }),
                true,
                || Ok(vec!["xterm-helper-textarea".into()]),
                || Ok(true),
                |_| Ok(Confirmation::Same),
            )
        };
        assert_eq!(shown(0), Ok(ShownCaret::Element));
        assert_eq!(shown(3), Ok(ShownCaret::Blocked));
    }

    #[test]
    fn multiple_selections_block_even_in_a_document_that_can_hide_its_caret() {
        let shown = |selection, text_field| {
            shown_caret(
                selection,
                text_field,
                || Err("no DOM"),
                || Err("not a text field"),
                |_| Err("no single range"),
            )
        };
        for text_field in [true, false] {
            assert_eq!(
                shown(Selection::Multiple, text_field),
                Ok(ShownCaret::Blocked)
            );
        }
        assert_eq!(shown(Selection::Absent, false), Ok(ShownCaret::Unknown));
        assert!(matches!(
            shown(Selection::Absent, true),
            Err(Refusal::Unreadable(_))
        ));
        let chosen = Selection::Single(cf::Range { loc: 4, len: 2 });
        assert_eq!(shown(chosen, false), Ok(ShownCaret::Blocked));
    }

    #[test]
    fn failed_confirmation_is_not_a_selection() {
        use super::super::{Anchoring, Post};

        let caret = cf::Range { loc: 4, len: 0 };
        for (confirmation, refusal) in [
            (
                Err("read budget spent"),
                Refusal::Unreadable("read budget spent"),
            ),
            (
                Ok(Confirmation::Moved),
                Refusal::Changed("caret moved during the read"),
            ),
        ] {
            let read = || {
                shown_caret(
                    Selection::Single(caret),
                    true,
                    || Ok(Vec::new()),
                    || Ok(true),
                    |_| confirmation,
                )
                .map(|shown| Focus {
                    application: ax::UiElement::with_app_pid(1),
                    element: ax::UiElement::with_app_pid(1),
                    shown,
                })
            };
            assert_eq!(read().err(), Some(refusal));
            let mut press = Anchoring::Pending;
            for _ in 0..2 {
                assert!(matches!(
                    press.look(read(), Post::Segment, Instant::now()),
                    Err(DeliveryError::FocusUnreadable)
                ));
                press.start(
                    Ok(Focus {
                        application: ax::UiElement::with_app_pid(1),
                        element: ax::UiElement::with_app_pid(1),
                        shown: ShownCaret::Selection(caret),
                    }),
                    &Default::default(),
                );
            }
        }
    }

    #[test]
    fn a_verified_selection_is_replaced_once_and_the_new_caret_confirms_return() {
        use super::super::{Anchoring, Observation, Post};

        let chosen = cf::Range { loc: 6, len: 3 };
        let after = cf::Range { loc: 11, len: 0 };
        let focus = |first, next| Focus {
            application: ax::UiElement::with_app_pid(1),
            element: ax::UiElement::with_app_pid(1),
            shown: shown_caret(
                Selection::Single(first),
                true,
                || Ok(Vec::new()),
                || Ok(true),
                |range| {
                    Ok(if range == next {
                        Confirmation::Same
                    } else {
                        Confirmation::Blocked
                    })
                },
            )
            .unwrap(),
        };
        let field = Default::default();
        let mut press = Anchoring::Pending;
        press.start(Ok(focus(chosen, chosen)), &field);
        let look = press.look(Ok(focus(chosen, chosen)), Post::Segment, Instant::now());
        press.accept(look.unwrap().unwrap(), &field).unwrap();
        press.after_typing("hello", Observation::OnNextPost);
        for (first, next) in [(chosen, chosen), (after, chosen), (chosen, after)] {
            assert!(matches!(
                press.look(Ok(focus(first, next)), Post::Return, Instant::now()),
                Err(DeliveryError::TextSelected)
            ));
        }
        assert!(matches!(
            press.look(Ok(focus(after, after)), Post::Return, Instant::now()),
            Ok(Some(super::super::LastLook::Caret(11)))
        ));
    }

    #[test]
    fn only_a_stable_writable_selection_can_be_chosen_for_replacement() {
        use super::super::{Anchoring, Post};

        let selection = Selection::Single(cf::Range { loc: 6, len: 3 });
        let focus = |shown| Focus {
            application: ax::UiElement::with_app_pid(1),
            element: ax::UiElement::with_app_pid(1),
            shown,
        };
        let read = |selection, writable, confirmation| {
            shown_caret(
                selection,
                true,
                || Ok(Vec::new()),
                || writable,
                |_| confirmation,
            )
        };
        let stable = Ok(Confirmation::Same);
        let editable = read(selection, Ok(true), stable).unwrap();
        for blocked in [
            read(Selection::Multiple, Ok(true), stable),
            read(selection, Ok(false), stable),
            read(selection, Ok(true), Ok(Confirmation::Blocked)),
            read(selection, Ok(true), Ok(Confirmation::Conflicting)),
        ] {
            assert_eq!(blocked, Ok(ShownCaret::Blocked));
            let blocked = blocked.unwrap();
            for (first, last) in [(editable, blocked), (blocked, editable)] {
                let mut press = Anchoring::Pending;
                press.start(Ok(focus(first)), &Default::default());
                for post in [
                    Post::Segment,
                    Post::ClosingSpace,
                    Post::Return,
                    Post::Replay,
                ] {
                    assert!(matches!(
                        press.look(Ok(focus(last)), post, Instant::now()),
                        Err(DeliveryError::TextSelected)
                    ));
                }
                assert!(matches!(
                    press.look(Ok(focus(editable)), Post::Segment, Instant::now()),
                    Err(DeliveryError::TextSelected)
                ));
            }
        }
        for failed in [
            read(selection, Err("no answer"), stable),
            read(selection, Ok(true), Err("no answer")),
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
