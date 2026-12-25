//! The characters beside the caret in the focused field, read through
//! Accessibility so inserted text can be spaced against them.
//!
//! Only a few characters on each side are read, never the field's whole value,
//! and they are never logged. The same read records the field, so streaming
//! can check that typing continues there.

use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::super::{Caret, DeliveryError};
use super::element;

/// The whole read's budget. Past it, the text goes in without context.
const READ_BUDGET: Duration = Duration::from_millis(100);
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
pub(super) enum UnsettableSelection {
    /// Typing or Return acts on the selection (the default, including IME
    /// compositions in kitty).
    Editable,
    /// Highlights terminal output that typing never replaces, and reports
    /// `fixed_caret` once nothing is highlighted.
    Highlight { fixed_caret: cf::Index },
}

impl UnsettableSelection {
    pub(super) fn highlight(
        self,
        selection: cf::Range,
        settable: impl FnOnce() -> Option<bool>,
    ) -> Option<cf::Index> {
        let Self::Highlight { fixed_caret } = self else {
            return None;
        };
        (selection.len > 0 && settable() == Some(false)).then_some(fixed_caret)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShownCaret {
    Selection(cf::Range),
    /// Highlighted terminal output that typing never replaces; holds the
    /// offset the terminal reports once nothing is highlighted.
    Highlight(cf::Index),
    /// xterm.js rewrites its hidden input, so its selection can't confirm typing.
    /// Its frame tracks the cursor but can drift after scrolling or a right-click.
    Element,
    Unknown,
}

/// The caret of `process`'s focused field, with unknown surroundings when the
/// field hides them, is secure, or answers too slowly.
pub(super) fn read(
    process: u32,
    unsettable: UnsettableSelection,
) -> (Caret, Result<Focus, Refusal>) {
    let deadline = Instant::now() + READ_BUDGET;
    let focus = read_focus_with(process, unsettable, deadline);
    let caret = focus
        .as_ref()
        .map_err(|refusal| refusal.reason())
        .and_then(|focus| context(focus, deadline))
        .unwrap_or_else(|reason| {
            tracing::debug!(reason, "caret context unknown");
            Caret::default()
        });
    (caret, focus)
}

/// Refuses a focus that takes no text: a password field, a control, or
/// anything in a web page or a list short of a text field.
pub(super) fn read_focus(process: u32, deadline: Instant) -> Result<Focus, Refusal> {
    read_focus_with(process, UnsettableSelection::Editable, deadline)
}

pub(super) fn read_focus_with(
    process: u32,
    unsettable: UnsettableSelection,
    deadline: Instant,
) -> Result<Focus, Refusal> {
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
    let selection = match kind(&role, subrole.as_deref()) {
        Kind::Never => return Err(NoText("focus takes no text")),
        Kind::Text => element::selection(&element, deadline).ok(),
        Kind::Other => None,
    };
    if selection.is_none()
        && element::has_ancestor(&element, &application, takes_keys_only_in_text, deadline)
            .map_err(Unreadable)?
    {
        return Err(NoText("a page or a list takes keys only in a text field"));
    }
    let shown = match selection {
        Some(selection) => {
            let classes = element::dom_classes(&element, deadline).map_err(Unreadable)?;
            shown_caret(unsettable, selection, &classes, || {
                element::is_selection_settable(&element, deadline).ok()
            })
        }
        None => ShownCaret::Unknown,
    };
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
            ShownCaret::Highlight(_) | ShownCaret::Element | ShownCaret::Unknown => None,
        }
    }

    // An element that lost focus still answers for itself.
    pub(super) fn check_focus(&self, deadline: Instant) -> Result<(), Refusal> {
        let now =
            element::focused_element(&self.application, deadline).map_err(Refusal::Unreadable)?;
        if !now.equal(&self.element) {
            return Err(Refusal::Unreadable("focus moved during the read"));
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
    /// The app didn't answer in time, or its answers disagreed.
    Unreadable(&'static str),
}

impl Refusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::NoText(reason) | Self::Unreadable(reason) => reason,
        }
    }

    pub(super) fn into_error(self) -> DeliveryError {
        match self {
            Self::NoText(_) => DeliveryError::NoTextField,
            Self::Unreadable(_) => DeliveryError::FocusUnreadable,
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
    unsettable: UnsettableSelection,
    selection: cf::Range,
    classes: &[String],
    settable: impl FnOnce() -> Option<bool>,
) -> ShownCaret {
    if classes.iter().any(|class| class == TERMINAL_INPUT_CLASS) {
        ShownCaret::Element
    } else if let Some(fixed_caret) = unsettable.highlight(selection, settable) {
        ShownCaret::Highlight(fixed_caret)
    } else {
        ShownCaret::Selection(selection)
    }
}

fn context(focus: &Focus, deadline: Instant) -> Result<Caret, &'static str> {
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
    fn a_web_terminals_hidden_input_shows_the_caret_without_its_selection() {
        let selection = cf::Range { loc: 6, len: 3 };

        assert_eq!(
            shown_caret(
                UnsettableSelection::Highlight { fixed_caret: 0 },
                selection,
                &["xterm-helper-textarea".into()],
                || panic!("hidden terminal input never asks settability"),
            ),
            ShownCaret::Element
        );
        assert_eq!(
            shown_caret(
                UnsettableSelection::Editable,
                selection,
                &["native-edit-context".into()],
                || Some(false),
            ),
            ShownCaret::Selection(selection)
        );
    }

    #[test]
    fn only_selected_text_a_screen_cannot_set_is_a_highlight() {
        for unsettable in [
            UnsettableSelection::Highlight { fixed_caret: 0 },
            UnsettableSelection::Editable,
        ] {
            for len in [0, 3] {
                for settable in [Some(false), Some(true), None] {
                    let selection = cf::Range { loc: 6, len };
                    let asks =
                        matches!(unsettable, UnsettableSelection::Highlight { .. }) && len > 0;
                    let shown = shown_caret(unsettable, selection, &[], || {
                        assert!(asks, "{unsettable:?} with {len} selected is never asked");
                        settable
                    });
                    let expected = if asks && settable == Some(false) {
                        ShownCaret::Highlight(0)
                    } else {
                        ShownCaret::Selection(selection)
                    };
                    assert_eq!(shown, expected, "{unsettable:?}, {len}, {settable:?}");
                }
            }
        }
    }

    #[test]
    fn an_unsettable_editable_selection_stops_the_return() {
        use super::super::{Anchoring, Observation, Post};

        let focus = |loc, len| Focus {
            application: ax::UiElement::with_app_pid(1),
            element: ax::UiElement::with_app_pid(1),
            shown: shown_caret(
                UnsettableSelection::Editable,
                cf::Range { loc, len },
                &[],
                || Some(false),
            ),
        };
        let mut press = Anchoring::Pending;
        press.start(Ok(focus(3, 0)), &Default::default());
        press.after_typing("hello", Observation::OnNextPost);

        let deadline = Instant::now() + READ_BUDGET;
        let composition = press.look(Ok(focus(8, 2)), Post::Return, deadline);

        assert!(matches!(composition, Err(DeliveryError::TextSelected)));
    }

    #[test]
    fn a_password_field_takes_no_typed_keys() {
        assert_eq!(kind("AXTextField", Some("AXSecureTextField")), Kind::Never);
        assert_eq!(kind("AXTextField", Some("AXSearchField")), Kind::Text);
    }
}
