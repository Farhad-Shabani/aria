//! Reads of another app's Accessibility elements. `limit` bounds each call
//! by what is left of a deadline.

use std::time::Instant;

use cidre::{arc, ax, cf, os};

/// Far deeper than any app nests its focus, so a loop in the tree ends.
const MAX_DEPTH: usize = 64;

pub(crate) fn focused_element(
    application: &ax::UiElement,
    deadline: Instant,
) -> Result<arc::R<ax::UiElement>, &'static str> {
    focus_of(application, deadline)?.ok_or("no focused element")
}

/// `None` when the app reports nothing in focus, as against no answer.
pub(crate) fn focus_of(
    application: &ax::UiElement,
    deadline: Instant,
) -> Result<Option<arc::R<ax::UiElement>>, &'static str> {
    limit(application, deadline)?;
    match application.focused_ui_element() {
        Ok(element) => Ok(Some(element)),
        Err(error) if is_absent(error) => Ok(None),
        Err(_) => Err("focus unreadable"),
    }
}

/// Which element counts as focused while a popup highlights a suggestion.
/// Chromium reports the suggestion, though keys still go to the field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PopupFocus {
    Suggestion,
    Field,
}

pub(crate) struct Focused {
    pub(crate) element: arc::R<ax::UiElement>,
    /// `element` is a field that stands in for a highlighted suggestion.
    pub(crate) popup_open: bool,
}

pub(crate) fn focus_in(
    application: &ax::UiElement,
    popup: PopupFocus,
    deadline: Instant,
) -> Result<Option<Focused>, &'static str> {
    settle_focus(
        || focus_of(application, deadline),
        |focused| match popup {
            PopupFocus::Suggestion => Ok(Lookup::NotAnItem),
            PopupFocus::Field => popup_field(focused, deadline),
        },
        |one, other| one.equal(other),
    )
    .map(|focused| {
        focused.map(|(element, popup_open)| Focused {
            element,
            popup_open,
        })
    })
}

enum Lookup<E> {
    NotAnItem,
    NoOwner,
    Field(E),
}

/// The focused element, or the field standing in for it, and whether it does.
/// An app can close the popup or highlight another row while the search runs,
/// and the person can leave. So the answer counts only while focus stays put.
fn settle_focus<E>(
    focus: impl Fn() -> Result<Option<E>, &'static str>,
    look_up: impl Fn(&E) -> Result<Lookup<E>, &'static str>,
    same: impl Fn(&E, &E) -> bool,
) -> Result<Option<(E, bool)>, &'static str> {
    const ATTEMPTS: usize = 4;
    let mut focused = focus()?;
    for _ in 0..ATTEMPTS {
        let Some(item) = focused else {
            return Ok(None);
        };
        let found = look_up(&item);
        if matches!(found, Ok(Lookup::NotAnItem)) {
            return Ok(Some((item, false)));
        }
        let now = focus()?;
        if now.as_ref().is_some_and(|now| same(now, &item)) {
            return Ok(Some(match found? {
                Lookup::Field(field) => (field, true),
                Lookup::NoOwner | Lookup::NotAnItem => (item, false),
            }));
        }
        focused = now;
    }
    Err("focus kept moving during the read")
}

fn popup_field(
    focused: &ax::UiElement,
    deadline: Instant,
) -> Result<Lookup<arc::R<ax::UiElement>>, &'static str> {
    // A button inside a popup can take real focus, and then the keys too.
    if !is_popup_item(&role(focused, deadline)?) {
        return Ok(Lookup::NotAnItem);
    }
    limit(focused, deadline)?;
    let chromium_only = cf::String::from_str("ChromeAXNodeId");
    match focused.attr_value(ax::Attr::with_string(&chromium_only)) {
        Ok(_) => {}
        Err(error) if gave_no_answer(error) => return Err("popup item unreadable"),
        Err(_) => return Ok(Lookup::NotAnItem),
    }
    let field = find_popup_field(
        &focused.retained(),
        |element| {
            if role(element, deadline)? == "AXWebArea" {
                return Ok(None);
            }
            parent_of(element, deadline)
        },
        |ancestor| text_fields_in(ancestor, deadline),
        |field| owned_by(field, deadline),
        |one, other| one.equal(other),
    )?;
    Ok(field.map_or(Lookup::NoOwner, Lookup::Field))
}

fn gave_no_answer(error: os::Error) -> bool {
    error == ax::err::CANNOT_COMPLETE || error == ax::err::INVALID_UI_ELEMENT
}

fn is_popup_item(role: &str) -> bool {
    matches!(role, "AXStaticText" | "AXMenuItem" | "AXRow" | "AXCell")
}

/// The field that owns a popup around `item`. The two share an ancestor, but
/// neither contains the other.
fn find_popup_field<E>(
    item: &E,
    parent: impl Fn(&E) -> Result<Option<E>, &'static str>,
    fields_in: impl Fn(&E) -> Result<Vec<E>, &'static str>,
    owned_by: impl Fn(&E) -> Result<Vec<E>, &'static str>,
    same: impl Fn(&E, &E) -> bool,
) -> Result<Option<E>, &'static str> {
    let holds = |elements: &[E], element: &E| elements.iter().any(|earlier| same(earlier, element));
    let mut around: Vec<E> = Vec::new();
    let mut tried: Vec<E> = Vec::new();
    let mut next = parent(item)?;
    for _ in 0..MAX_DEPTH {
        let Some(ancestor) = next else {
            return Ok(None);
        };
        if !around.is_empty() {
            for field in fields_in(&ancestor)? {
                if holds(&tried, &field) {
                    continue;
                }
                let owned = owned_by(&field)?;
                if owned.iter().any(|popup| holds(&around, popup)) {
                    return Ok(Some(field));
                }
                tried.push(field);
            }
        }
        next = parent(&ancestor)?;
        around.push(ancestor);
    }
    Err("accessibility tree too deep")
}

fn text_fields_in(
    element: &ax::UiElement,
    deadline: Instant,
) -> Result<Vec<arc::R<ax::UiElement>>, &'static str> {
    const MAX_FIELDS: i32 = 64;
    limit(element, deadline)?;
    let predicate = cf::DictionaryOf::with_keys_values(
        &[
            &*cf::String::from_str("AXSearchKey"),
            &*cf::String::from_str("AXDirection"),
            &*cf::String::from_str("AXResultsLimit"),
        ],
        &[
            cf::String::from_str("AXTextFieldSearchKey").as_type_ref(),
            cf::String::from_str("AXDirectionNext").as_type_ref(),
            cf::Number::tagged_i32(MAX_FIELDS).as_type_ref(),
        ],
    );
    let attribute = cf::String::from_str("AXUIElementsForSearchPredicate");
    let found = parameterized(element, ax::ParamAttr::with_string(&attribute), &predicate);
    // Running out of time also looks like finding nothing.
    limit(element, deadline)?;
    Ok(found.map_or_else(Vec::new, |found| retained_elements(&found)))
}

fn owned_by(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<Vec<arc::R<ax::UiElement>>, &'static str> {
    limit(field, deadline)?;
    let attribute = cf::String::from_str("AXOwns");
    match field.attr_value(ax::Attr::with_string(&attribute)) {
        Ok(owned) => Ok(retained_elements(&owned)),
        Err(error) if gave_no_answer(error) => Err("popup owner unreadable"),
        Err(_) => Ok(Vec::new()),
    }
}

fn retained_elements(value: &cf::Type) -> Vec<arc::R<ax::UiElement>> {
    items(value)
        .into_iter()
        .flatten()
        .filter_map(ui_element)
        .map(|element| element.retained())
        .collect()
}

pub(crate) fn role(element: &ax::UiElement, deadline: Instant) -> Result<String, &'static str> {
    limit(element, deadline)?;
    element
        .attr_value(ax::attr::role())
        .ok()
        .and_then(|role| role.try_as_string().map(|role| role.to_string()))
        .ok_or("role unreadable")
}

/// `None` when the element has no subrole, as most don't.
pub(crate) fn subrole(
    element: &ax::UiElement,
    deadline: Instant,
) -> Result<Option<String>, &'static str> {
    limit(element, deadline)?;
    match element.attr_value(ax::attr::subrole()) {
        Ok(subrole) => subrole
            .try_as_string()
            .map(|subrole| Some(subrole.to_string()))
            .ok_or("subrole is not a string"),
        Err(error) if is_absent(error) => Ok(None),
        Err(_) => Err("subrole unreadable"),
    }
}

/// Empty outside a web view.
pub(crate) fn dom_classes(
    element: &ax::UiElement,
    deadline: Instant,
) -> Result<Vec<String>, &'static str> {
    limit(element, deadline)?;
    let attribute = cf::String::from_str("AXDOMClassList");
    let classes = match element.attr_value(ax::Attr::with_string(&attribute)) {
        Ok(classes) => classes,
        Err(error) if is_absent(error) => return Ok(Vec::new()),
        Err(_) => return Err("DOM classes unreadable"),
    };
    Ok(items(&classes)
        .ok_or("DOM classes are not a list")?
        .filter_map(|class| class.try_as_string().map(|class| class.to_string()))
        .collect())
}

pub(crate) fn has_ancestor(
    element: &ax::UiElement,
    application: &ax::UiElement,
    matches: impl Fn(&str) -> bool,
    deadline: Instant,
) -> Result<bool, &'static str> {
    walk_up(
        element.retained(),
        |element| parent_of(element, deadline),
        |ancestor| ancestor.equal(application),
        |ancestor| Ok(matches(&role(ancestor, deadline)?)),
    )
}

pub(crate) fn is_address_bar(
    field: &ax::UiElement,
    application: &ax::UiElement,
    deadline: Instant,
) -> Result<bool, &'static str> {
    if role(field, deadline)? != "AXTextField"
        || subrole(field, deadline)?.as_deref() == Some("AXSearchField")
    {
        return Ok(false);
    }
    let mut bar = AddressBar::default();
    walk_up(
        field.retained(),
        |element| parent_of(element, deadline),
        |ancestor| ancestor.equal(application),
        |ancestor| {
            let role = role(ancestor, deadline)?;
            let subrole = if bar.needs_subrole(&role) {
                subrole(ancestor, deadline)?
            } else {
                None
            };
            Ok(bar.visit(&role, subrole.as_deref()))
        },
    )?;
    bar.matches(|| {
        limit(field, deadline)?;
        match field.attr_value(ax::Attr::with_string(cf::str!(c"AXIdentifier"))) {
            Ok(value) => value
                .try_as_string()
                .map(is_safari_address_field)
                .ok_or("field identifier is not a string"),
            Err(error) if is_absent(error) => Ok(false),
            Err(_) => Err("field identifier unreadable"),
        }
    })
}

fn is_safari_address_field(id: &cf::String) -> bool {
    id.equal(cf::str!(c"WEB_BROWSER_ADDRESS_AND_SEARCH_FIELD"))
}

#[derive(Default)]
struct AddressBar {
    application_group: bool,
    toolbar: bool,
}

impl AddressBar {
    fn needs_subrole(&self, role: &str) -> bool {
        role == "AXGroup" && !self.toolbar
    }

    fn visit(&mut self, role: &str, subrole: Option<&str>) -> bool {
        match role {
            "AXWindow" => return true,
            // A web page can expose a toolbar of its own.
            "AXWebArea" => {
                self.toolbar = false;
                return true;
            }
            "AXToolbar" => self.toolbar = true,
            _ if self.needs_subrole(role) && subrole == Some("AXApplicationGroup") => {
                self.application_group = true;
            }
            _ => {}
        }
        false
    }

    fn matches(
        &self,
        safari_field: impl FnOnce() -> Result<bool, &'static str>,
    ) -> Result<bool, &'static str> {
        Ok(self.toolbar && (self.application_group || safari_field()?))
    }
}

/// Every element but the application has a parent, so a walk that ends
/// short of the application proves nothing.
fn walk_up<E>(
    start: E,
    parent: impl Fn(&E) -> Result<Option<E>, &'static str>,
    is_application: impl Fn(&E) -> bool,
    mut matches: impl FnMut(&E) -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    let mut next = parent(&start)?;
    for _ in 0..MAX_DEPTH {
        let ancestor = next.ok_or("the tree ends short of the app")?;
        if is_application(&ancestor) {
            return Ok(false);
        }
        if matches(&ancestor)? {
            return Ok(true);
        }
        next = parent(&ancestor)?;
    }
    Err("accessibility tree too deep")
}

fn parent_of(
    element: &ax::UiElement,
    deadline: Instant,
) -> Result<Option<arc::R<ax::UiElement>>, &'static str> {
    limit(element, deadline)?;
    match element.attr_value(ax::attr::parent()) {
        Ok(parent) => ui_element(&parent)
            .map(|parent| Some(parent.retained()))
            .ok_or("parent is not an element"),
        Err(error) if is_absent(error) => Ok(None),
        Err(_) => Err("parent unreadable"),
    }
}

/// The element lacks the attribute. Any other error means the app gave no
/// answer.
pub(crate) fn is_absent(error: os::Error) -> bool {
    error == ax::err::ATTR_UNSUPPORTED || error == ax::err::NO_VALUE
}

pub(crate) fn selection(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<cf::Range, &'static str> {
    match shown_selection(field, deadline)? {
        Selection::Single(range) => Ok(range),
        Selection::Absent => Err("no selection"),
        Selection::Multiple => Err("multiple selections"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Absent,
    Single(cf::Range),
    Multiple,
}

pub(crate) fn shown_selection(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<Selection, &'static str> {
    match primary_selection(field, deadline)? {
        Some(range) => Ok(Selection::Single(range)),
        None => Ranges::read(field, deadline)?.selection(),
    }
}

fn primary_selection(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<Option<cf::Range>, &'static str> {
    limit(field, deadline)?;
    match field.attr_value(ax::attr::selected_text_range()) {
        Ok(value) => selection_range(&value).map(Some).ok_or("invalid selection"),
        Err(error) if is_absent(error) => Ok(None),
        Err(_) => Err("selection unreadable"),
    }
}

enum Ranges {
    Absent,
    Empty,
    One(cf::Range),
    Multiple,
}

impl Ranges {
    fn read(field: &ax::UiElement, deadline: Instant) -> Result<Self, &'static str> {
        limit(field, deadline)?;
        let value = match field.attr_value(ax::attr::selected_text_ranges()) {
            Ok(value) => value,
            Err(error) if is_absent(error) => return Ok(Self::Absent),
            Err(_) => return Err("selection list unreadable"),
        };
        let mut ranges = items(&value).ok_or("invalid selection list")?;
        let Some(first) = ranges.next() else {
            return Ok(Self::Empty);
        };
        let first = selection_range(first).ok_or("invalid selection")?;
        Ok(if ranges.next().is_some() {
            Self::Multiple
        } else {
            Self::One(first)
        })
    }

    fn selection(self) -> Result<Selection, &'static str> {
        match self {
            Self::One(range) => Ok(Selection::Single(range)),
            Self::Absent => Ok(Selection::Absent),
            Self::Multiple => Ok(Selection::Multiple),
            Self::Empty => Err("no single caret"),
        }
    }

    fn confirms(
        self,
        expected: cf::Range,
        primary: impl FnOnce() -> Result<Option<cf::Range>, &'static str>,
    ) -> Result<Confirmation, &'static str> {
        let compare = |range: cf::Range| {
            if range == expected {
                Confirmation::Same
            } else if range.len == 0 && expected.len == 0 {
                Confirmation::Moved
            } else {
                Confirmation::Blocked
            }
        };
        match self {
            Self::Multiple => return Ok(Confirmation::Blocked),
            Self::One(range) if range != expected => return Ok(compare(range)),
            Self::Empty if expected.len > 0 => return Ok(Confirmation::Conflicting),
            _ => {}
        }
        match primary()? {
            Some(range) => Ok(compare(range)),
            None if matches!(self, Self::One(_)) => Ok(Confirmation::Same),
            None => Err("no selection"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Confirmation {
    Same,
    Moved,
    Blocked,
    // An empty list cannot authorize replacing selected text, but neither
    // does it prove a selection left by undo has gone away.
    Conflicting,
}

impl Confirmation {
    fn is_same(self) -> Option<bool> {
        match self {
            Self::Same => Some(true),
            Self::Blocked => Some(false),
            Self::Moved | Self::Conflicting => None,
        }
    }
}

pub(crate) fn confirm_selection(
    field: &ax::UiElement,
    expected: cf::Range,
    deadline: Instant,
) -> Result<Confirmation, &'static str> {
    // AXSelectedTextRange alone can describe only the primary selection.
    Ranges::read(field, deadline)?.confirms(expected, || primary_selection(field, deadline))
}

pub(crate) fn single_selection(
    field: &ax::UiElement,
    expected: cf::Range,
    deadline: Instant,
) -> Option<bool> {
    confirm_selection(field, expected, deadline).ok()?.is_same()
}

pub(crate) fn is_selection_settable(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<bool, &'static str> {
    // Tracking falls back to the field on an explicit false. An unsupported
    // attribute cannot establish that the caret stays put as text lands.
    limit(field, deadline)?;
    field
        .is_settable(ax::attr::selected_text_range())
        .map_err(|_| "selection settability unreadable")
}

pub(crate) fn is_selected_text_settable(
    field: &ax::UiElement,
    deadline: Instant,
) -> Result<bool, &'static str> {
    limit(field, deadline)?;
    writable(field.is_settable(ax::attr::selected_text()))
}

fn writable(result: Result<bool, os::Error>) -> Result<bool, &'static str> {
    match result {
        Ok(settable) => Ok(settable),
        Err(error) if error == ax::err::ATTR_UNSUPPORTED => Ok(false),
        Err(_) => Err("attribute settability unreadable"),
    }
}

pub(crate) fn can_replace_selection(
    field: &ax::UiElement,
    application: &ax::UiElement,
    deadline: Instant,
) -> Result<bool, &'static str> {
    can_replace_with(
        || {
            limit(field, deadline)?;
            writable(field.is_settable(ax::attr::selected_text_range()))
        },
        || is_selected_text_settable(field, deadline),
        || {
            limit(field, deadline)?;
            Ok(writable(field.is_settable(ax::attr::value()))?
                && has_ancestor(field, application, |role| role == "AXWebArea", deadline)?)
        },
    )
}

fn can_replace_with(
    range_writable: impl FnOnce() -> Result<bool, &'static str>,
    text_writable: impl FnOnce() -> Result<bool, &'static str>,
    web_writable: impl FnOnce() -> Result<bool, &'static str>,
) -> Result<bool, &'static str> {
    // A web editor can accept keys and expose AXValue for writing without
    // implementing AXSelectedText writes.
    Ok(range_writable()? && (text_writable()? || web_writable()?))
}

pub(crate) fn text(element: &ax::UiElement, deadline: Instant) -> Result<String, &'static str> {
    limit(element, deadline)?;
    element
        .attr_value(ax::attr::value())
        .ok()
        .and_then(|value| value.try_as_string().map(|text| text.to_string()))
        .ok_or("text unreadable")
}

/// The field's length in UTF-16 units.
pub(crate) fn field_length(field: &ax::UiElement, deadline: Instant) -> Result<i64, &'static str> {
    limit(field, deadline)?;
    field
        .attr_value(ax::attr::num_chars())
        .ok()
        .and_then(|count| count.try_as_number().and_then(cf::Number::to_i64))
        .ok_or("field length unreadable")
}

/// The range an Accessibility selection attribute holds, or `None` when the
/// application answered with another type.
fn selection_range(value: &cf::Type) -> Option<cf::Range> {
    let range = ax_value(value)?.cf_range()?;
    (range.loc >= 0 && range.len >= 0 && range.loc.checked_add(range.len).is_some())
        .then_some(range)
}

#[allow(
    unsafe_code,
    reason = "AXValue is a transparent CF type; the runtime type is checked before casting"
)]
pub(crate) fn ax_value(value: &cf::Type) -> Option<&ax::Value> {
    if value.get_type_id() != ax::Value::type_id() {
        return None;
    }
    // SAFETY: the type ID identifies an AXValue, and the borrow retains its owner.
    Some(unsafe { &*std::ptr::from_ref(value).cast::<ax::Value>() })
}

#[allow(
    unsafe_code,
    reason = "AXUIElement is a transparent CF type; the runtime type is checked before casting"
)]
pub(crate) fn ui_element(value: &cf::Type) -> Option<&ax::UiElement> {
    if value.get_type_id() != ax::UiElement::type_id() {
        return None;
    }
    // SAFETY: the type ID identifies an AXUIElement, and the borrow retains its owner.
    Some(unsafe { &*std::ptr::from_ref(value).cast::<ax::UiElement>() })
}

#[allow(
    unsafe_code,
    reason = "no public API gives an AX window's WindowServer number"
)]
pub(crate) fn window_number(window: &ax::UiElement) -> Option<cidre::cg::WindowId> {
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn _AXUIElementGetWindow(
            element: &ax::UiElement,
            window: *mut cidre::cg::WindowId,
        ) -> cidre::os::Status;
    }
    let mut number = cidre::cg::WINDOW_ID_NULL;
    // SAFETY: `window` is a live AXUIElement for the call, and `number` is a
    // writable `CGWindowID`.
    let status = unsafe { _AXUIElementGetWindow(window, &raw mut number) };
    (status.is_ok() && number != cidre::cg::WINDOW_ID_NULL).then_some(number)
}

/// Accessibility lists windows front to back.
pub(crate) fn is_first_window(
    application: &ax::UiElement,
    window: &cf::Type,
    deadline: Instant,
) -> Result<bool, &'static str> {
    limit(application, deadline)?;
    let windows = application
        .attr_value(ax::attr::windows())
        .map_err(|_| "window list unreadable")?;
    let first = items(&windows)
        .ok_or("window list is not a list")?
        .next()
        .ok_or("no windows")?;
    Ok(first.equal(window))
}

#[allow(
    unsafe_code,
    reason = "cidre 0.28 has no checked cast to CFArray; the runtime type is \
              checked before casting, and the invariants live on the SAFETY comments"
)]
pub(crate) fn items(value: &cf::Type) -> Option<impl Iterator<Item = &cf::Type>> {
    if value.get_type_id() != cf::Array::type_id() {
        return None;
    }
    // SAFETY: the type ID identifies a CFArray, and the borrow retains its owner.
    let list = unsafe { &*std::ptr::from_ref::<cf::Type>(value).cast::<cf::Array>() };
    Some((0..list.len()).filter_map(move |index| {
        // SAFETY: `index` is in bounds, and Accessibility lists only CF
        // objects, which `list` keeps alive for this borrow.
        unsafe { list.get(index).cast::<cf::Type>().as_ref() }
    }))
}

/// Bounds the next Accessibility call by what is left of the budget.
pub(crate) fn limit(element: &ax::UiElement, deadline: Instant) -> Result<(), &'static str> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|remaining| !remaining.is_zero())
        .ok_or("read budget spent")?;
    element
        .set_messaging_timeout_secs(remaining.as_secs_f32())
        .map_err(|_| "timeout refused")
}

pub(crate) fn string_for_range(
    field: &ax::UiElement,
    loc: cf::Index,
    len: cf::Index,
) -> Option<String> {
    let range = ax::Value::with_cf_range(&cf::Range { loc, len });
    let text = parameterized(field, ax::param_attr::string_for_range(), &range)?;
    let text = text.try_as_string()?;
    Some(decode(
        (0..text.len()).map(|index| text.character_at_index(index)),
    ))
}

#[allow(
    unsafe_code,
    reason = "cidre 0.28 wraps no parameterized attribute read; the \
              invariants live on the SAFETY comment below"
)]
pub(crate) fn parameterized(
    element: &ax::UiElement,
    attribute: &ax::ParamAttr,
    parameter: &cf::Type,
) -> Option<arc::R<cf::Type>> {
    let mut value: Option<arc::R<cf::Type>> = None;
    // SAFETY: every reference outlives the call. On success the function
    // stores one retained object in `value`, which `arc::R` then owns.
    let status = unsafe {
        AXUIElementCopyParameterizedAttributeValue(element, attribute, parameter, &mut value)
    };
    if status.is_err() {
        return None;
    }
    value
}

/// Decodes UTF-16 and drops unpaired halves, which a read starting or ending
/// inside a surrogate pair returns.
pub(crate) fn decode(units: impl IntoIterator<Item = u16>) -> String {
    char::decode_utf16(units).filter_map(Result::ok).collect()
}

#[allow(
    unsafe_code,
    reason = "declares the Accessibility call cidre does not wrap"
)]
unsafe extern "C-unwind" {
    fn AXUIElementCopyParameterizedAttributeValue(
        element: &ax::UiElement,
        attribute: &ax::ParamAttr,
        parameter: &cf::Type,
        value: *mut Option<arc::R<cf::Type>>,
    ) -> ax::Error;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_field_that_owns_the_open_popup_stands_in_for_it() {
        // item < rows < popup < editor < page. Both outer levels hold fields.
        let parent = |element: &&str| match *element {
            "item" => Ok(Some("rows")),
            "rows" => Ok(Some("popup")),
            "popup" => Ok(Some("editor")),
            "editor" => Ok(Some("page")),
            "gone" => Err("parent unreadable"),
            _ => Ok(None),
        };
        let find = |item: &'static str, owners: &[(&str, &'static str)]| {
            find_popup_field(
                &item,
                parent,
                |ancestor| {
                    Ok(match *ancestor {
                        "editor" => vec!["find box", "text"],
                        "page" => vec!["find box", "text", "search"],
                        _ => Vec::new(),
                    })
                },
                |field| {
                    let owned = owners.iter().filter(|(owner, _)| owner == field);
                    Ok(owned.map(|(_, popup)| *popup).collect())
                },
                |one, other| one == other,
            )
        };
        assert_eq!(find("item", &[("text", "popup")]), Ok(Some("text")));
        assert_eq!(find("item", &[("search", "popup")]), Ok(Some("search")));
        assert_eq!(find("item", &[("text", "another popup")]), Ok(None));
        assert_eq!(find("item", &[]), Ok(None));
        assert_eq!(
            find("gone", &[("text", "popup")]),
            Err("parent unreadable"),
            "an unreadable popup is not a focus change"
        );
    }

    #[test]
    fn a_popup_that_changes_during_the_search_is_read_again() {
        let settle = |reads: &[Option<&'static str>]| {
            let reads = std::cell::RefCell::new(reads.iter().copied());
            settle_focus(
                || Ok(reads.borrow_mut().next().expect("no further read")),
                |element| {
                    Ok(match *element {
                        "row" | "next row" => Lookup::Field("field"),
                        "list row" => Lookup::NoOwner,
                        "gone" => return Err("popup item unreadable"),
                        _ => Lookup::NotAnItem,
                    })
                },
                |one, other| one == other,
            )
        };
        let (row, field) = (Some("row"), Some("field"));

        assert_eq!(settle(&[field]), Ok(Some(("field", false))));
        assert_eq!(settle(&[row, row]), Ok(Some(("field", true))));
        assert_eq!(settle(&[row, field]), Ok(Some(("field", false))));
        assert_eq!(
            settle(&[row, Some("next row"), Some("next row")]),
            Ok(Some(("field", true)))
        );
        assert_eq!(
            settle(&[Some("list row"), Some("list row")]),
            Ok(Some(("list row", false)))
        );
        assert_eq!(settle(&[row, None]), Ok(None));
        assert_eq!(
            settle(&[Some("gone"), field]),
            Ok(Some(("field", false))),
            "a row the app removed says nothing about focus"
        );
        assert_eq!(
            settle(&[Some("gone"), Some("gone")]),
            Err("popup item unreadable")
        );
    }

    #[test]
    fn a_focused_control_inside_a_popup_never_passes_for_its_field() {
        assert!(!is_popup_item("AXButton"));
        assert!(is_popup_item("AXStaticText"));
    }

    #[test]
    #[allow(unsafe_code, reason = "only a raw list can hold what isn't an object")]
    fn an_empty_slot_in_a_list_is_no_item() {
        let slots = [std::ptr::null::<std::ffi::c_void>(); 2];
        // SAFETY: `slots` has two values, and without callbacks the list never
        // follows them.
        let list = unsafe { cf::Array::create_in(slots.as_ptr().cast(), 2, None, None) }.unwrap();

        assert_eq!(items(&list).unwrap().count(), 0);
    }

    #[test]
    fn only_native_address_bars_block_automatic_submission() {
        let classify = |id: Option<&cf::String>, path: &[(&str, Option<&str>)]| {
            let mut bar = AddressBar::default();
            for &(role, subrole) in path {
                if bar.visit(role, subrole) {
                    break;
                }
            }
            bar.matches(|| Ok(id.is_some_and(is_safari_address_field)))
                .unwrap()
        };
        let group = ("AXGroup", None);
        let application_group = ("AXGroup", Some("AXApplicationGroup"));
        let toolbar = ("AXToolbar", None);
        let web = ("AXWebArea", None);
        let window = ("AXWindow", None);
        let safari = Some(cf::str!(c"WEB_BROWSER_ADDRESS_AND_SEARCH_FIELD"));
        let find = Some(cf::str!(c"FindBannerSearchField"));

        assert!(classify(safari, &[group, toolbar, window]));
        assert!(classify(None, &[application_group, toolbar, group, window]));
        assert!(!classify(None, &[group, toolbar, window]));
        assert!(!classify(safari, &[toolbar, web, window]));
        assert!(!classify(None, &[application_group, toolbar, web, window]));
        assert!(!classify(None, &[group, web, window]));
        assert!(!classify(find, &[group, window]));
        assert!(!classify(
            None,
            &[group, toolbar, application_group, window]
        ));
    }

    #[test]
    fn range_readback_checks_the_external_type() {
        let range = cf::Range { loc: 2, len: 3 };
        let value = ax::Value::with_cf_range(&range);
        let actual = selection_range(&value).expect("AX range");
        assert_eq!(actual.loc, range.loc);
        assert_eq!(actual.len, range.len);
        assert!(selection_range(&cf::String::from_str("wrong type")).is_none());
    }

    #[test]
    fn an_empty_range_list_needs_a_stable_bare_primary_caret() {
        let caret = cf::Range { loc: 3, len: 0 };
        let next = cf::Range { loc: 4, len: 0 };
        let chosen = cf::Range { loc: 3, len: 4 };
        assert_eq!(
            Ranges::Empty.confirms(caret, || Ok(Some(caret))),
            Ok(Confirmation::Same)
        );
        assert_eq!(
            Ranges::Empty.confirms(caret, || Ok(Some(next))),
            Ok(Confirmation::Moved)
        );
        assert!(Ranges::Empty.confirms(caret, || Ok(None)).is_err());
        let conflict = Ranges::Empty.confirms(chosen, || Ok(Some(chosen))).unwrap();
        assert_eq!(conflict, Confirmation::Conflicting);
        assert_eq!(conflict.is_same(), None);
        assert_eq!(
            Ranges::One(next).confirms(caret, || Ok(Some(caret))),
            Ok(Confirmation::Moved)
        );
        assert_eq!(
            Ranges::Multiple.confirms(caret, || Ok(Some(caret))),
            Ok(Confirmation::Blocked)
        );
        assert_eq!(
            Ranges::One(caret).confirms(caret, || Ok(None)),
            Ok(Confirmation::Same)
        );
        assert_eq!(
            Ranges::One(caret).confirms(caret, || Err("timeout")),
            Err("timeout")
        );
        assert!(Ranges::Empty.selection().is_err());
    }

    #[test]
    fn an_unsupported_write_blocks_replacement_but_a_failed_probe_is_unreadable() {
        let can_replace = |range, text, web| {
            can_replace_with(|| writable(range), || writable(text), || writable(web))
        };
        let yes = Ok(true);
        let unsupported = Err(ax::err::ATTR_UNSUPPORTED);
        assert_eq!(can_replace(unsupported, yes, yes), Ok(false));
        assert_eq!(can_replace(yes, Ok(false), unsupported), Ok(false));
        assert_eq!(can_replace(yes, unsupported, yes), Ok(true));
        assert_eq!(
            can_replace(yes, yes, Err(ax::err::CANNOT_COMPLETE)),
            Ok(true)
        );
        for error in [ax::err::CANNOT_COMPLETE, ax::err::NO_VALUE] {
            assert!(can_replace(Err(error), yes, yes).is_err());
            assert!(can_replace(yes, Err(error), yes).is_err());
            assert!(can_replace(yes, Ok(false), Err(error)).is_err());
        }
    }

    /// Walks a chain of roles, `None` marking a missing parent link.
    fn walk(chain: &[Option<&str>]) -> Result<bool, &'static str> {
        walk_up(
            0,
            |&at| match chain.get(at + 1) {
                Some(Some(_)) => Ok(Some(at + 1)),
                Some(None) | None => Ok(None),
            },
            |&at| chain[at] == Some("AXApplication"),
            |&at| Ok(chain[at] == Some("AXList")),
        )
    }

    #[test]
    fn a_walk_must_reach_the_app_to_clear_an_element() {
        let native = [Some("AXGroup"), Some("AXWindow"), Some("AXApplication")];
        let listed = [Some("AXGroup"), Some("AXList"), Some("AXApplication")];
        let cut = [Some("AXGroup"), Some("AXGroup"), None, Some("AXList")];

        assert_eq!(walk(&native), Ok(false));
        assert_eq!(walk(&listed), Ok(true));
        assert!(walk(&cut).is_err());
    }

    #[test]
    fn only_a_missing_attribute_reads_as_absent() {
        assert!(is_absent(ax::err::ATTR_UNSUPPORTED));
        assert!(is_absent(ax::err::NO_VALUE));
        assert!(!is_absent(ax::err::CANNOT_COMPLETE));
        assert!(!is_absent(ax::err::API_DISABLED));
    }

    #[test]
    fn a_read_inside_a_surrogate_pair_keeps_the_whole_characters() {
        let pizza: Vec<u16> = "🍕.".encode_utf16().collect();
        assert_eq!(decode(pizza[1..].iter().copied()), ".");
        assert_eq!(decode(pizza[..1].iter().copied()), "");
        assert_eq!(decode(pizza.iter().copied()), "🍕.");
    }
}
