//! Without a reliable caret offset, streamed typing checks the field's identity.
//! If focus is unreadable, only a pinned paste can proceed.
//!
//! The caller can follow a moved caret if nothing is selected. The first
//! segment can replace text selected when the press began. Later segments
//! can replace a selected inline completion, but Return would accept it.
//!
//! Smart quotes change characters but not length, so the caret's offset
//! decides first. If an app changed the length, the last typed characters
//! before the caret decide instead. They are never logged.
//!
//! Undo can put the caret back where typing began before Aria sees it move.
//! Only a field whose selection Accessibility cannot set, such as a terminal,
//! or one that just took marked text, can keep typing at that offset without
//! proof the caret moved.
//!
//! The closing space types last, before a word already after the caret:
//! "open src" streamed before `notes` → `open src notes`. Outside a terminal
//! or marked text, it needs the caret at its expected offset with nothing
//! selected.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::caret::{self, Focus, Refusal, ShownCaret};
use super::{element, placement};
use crate::delivery::{DeliveryError, Rect, TargetFocus};

mod watch;
use watch::{Evidence, FirstCheck, Seen, Watch};

/// How long a busy app may take to apply the last segment.
const CATCH_UP_BUDGET: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// UTF-16 units of the last segment compared with the text before the caret.
const ENDING_UNITS: usize = 16;
/// Fewer units than this can repeat anywhere in a field, so short paced
/// posts extend the previous ending and shorter endings never mark a place.
const MIN_ENDING_UNITS: usize = 3;

// UiElement is Send but not Sync. Only the overlay locks it so typing
// never waits for a caret read.
#[derive(Default)]
pub(super) struct RecordingField {
    element: OnceLock<Mutex<arc::R<ax::UiElement>>>,
    chosen: OnceLock<cf::Range>,
    chosen_active: AtomicBool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Spot {
    Offset(cf::Index),
    Element,
}

pub(super) struct FieldLook {
    pub(super) position: Result<(Spot, Rect), Refusal>,
    pub(super) focus: TargetFocus,
}

impl RecordingField {
    pub(super) fn set_chosen(&self, selection: cf::Range) {
        if self.chosen.set(selection).is_ok() {
            self.chosen_active.store(true, Ordering::Release);
        }
    }

    pub(super) fn clear_chosen(&self) {
        self.chosen_active.store(false, Ordering::Release);
    }

    fn allows_selection(&self, selection: cf::Range) -> bool {
        if !self.chosen_active.load(Ordering::Acquire) {
            return false;
        }
        if self.chosen.get() == Some(&selection) {
            return true;
        }
        self.clear_chosen();
        false
    }

    pub(super) fn look(
        &self,
        process: u32,
        unsettable: caret::UnsettableSelection,
        measure_overlay: bool,
        in_front: impl Fn() -> bool,
    ) -> FieldLook {
        const BEHIND: Refusal = Refusal::NoText("another app is in front");
        const UNMEASURED: Refusal = Refusal::Unreadable("caret position unreadable");
        if !in_front() {
            return FieldLook {
                position: Err(BEHIND),
                focus: TargetFocus::Unknown,
            };
        }
        let deadline = Instant::now() + placement::READ_BUDGET;
        let focus = match caret::read_focus_with(process, unsettable, deadline) {
            Ok(focus) => focus,
            Err(refusal @ Refusal::NoText(_)) => {
                let target_focus = if in_front() {
                    TargetFocus::Blocked
                } else {
                    TargetFocus::Unknown
                };
                return FieldLook {
                    position: Err(refusal),
                    focus: target_focus,
                };
            }
            Err(refusal @ Refusal::Unreadable(_)) => {
                return FieldLook {
                    position: Err(refusal),
                    focus: TargetFocus::Unknown,
                };
            }
        };
        if !measure_overlay {
            let target_focus = self.target_focus(&focus, in_front());
            return FieldLook {
                position: Err(UNMEASURED),
                focus: target_focus,
            };
        }
        let mut focus_valid = true;
        let position = self.measure(&focus, |spot| {
            let rect = match spot {
                Spot::Offset(offset) => placement::caret(&focus.element, offset, deadline),
                Spot::Element => placement::element_caret(&focus.element, deadline),
            }
            .ok_or(UNMEASURED)?;
            if let Err(refusal) = focus.check_focus(deadline) {
                focus_valid = false;
                return Err(refusal);
            }
            if !in_front() {
                return Err(BEHIND);
            }
            Ok(rect)
        });
        let target_focus = if focus_valid {
            self.target_focus(&focus, in_front())
        } else {
            TargetFocus::Unknown
        };
        FieldLook {
            position,
            focus: target_focus,
        }
    }

    fn target_focus(&self, focus: &Focus, in_front: bool) -> TargetFocus {
        if !in_front {
            return TargetFocus::Unknown;
        }
        if let Some(field) = self.element.get() {
            let Ok(bound) = field.try_lock() else {
                return TargetFocus::Unknown;
            };
            if !bound.equal(&focus.element) {
                return TargetFocus::Blocked;
            }
        }
        match focus.shown {
            ShownCaret::Selection(selection) if selection.len > 0 => {
                if self.allows_selection(selection) {
                    TargetFocus::Ready
                } else {
                    TargetFocus::Blocked
                }
            }
            ShownCaret::Selection(_) => {
                self.clear_chosen();
                TargetFocus::Ready
            }
            ShownCaret::Highlight(_) | ShownCaret::Element | ShownCaret::Unknown => {
                TargetFocus::Ready
            }
        }
    }

    fn measure(
        &self,
        focus: &Focus,
        read: impl FnOnce(Spot) -> Result<Rect, Refusal>,
    ) -> Result<(Spot, Rect), Refusal> {
        const ELSEWHERE: Refusal = Refusal::NoText("no caret in the dictated field");
        let was_bound = self.element.get().is_some();
        let spot = self.spot(focus).ok_or(ELSEWHERE)?;
        let rect = read(spot)?;
        if !was_bound {
            self.spot(focus).ok_or(ELSEWHERE)?;
        }
        Ok((spot, rect))
    }

    pub(super) fn spot(&self, focus: &Focus) -> Option<Spot> {
        if let Some(field) = self.element.get()
            && !field.try_lock().ok()?.equal(&focus.element)
        {
            return None;
        }
        match focus.shown {
            ShownCaret::Element => Some(Spot::Element),
            ShownCaret::Selection(selection) if selection.len == 0 => {
                Some(Spot::Offset(selection.loc))
            }
            ShownCaret::Selection(_) | ShownCaret::Highlight(_) | ShownCaret::Unknown => None,
        }
    }
}

pub enum Anchoring {
    Pending,
    /// Nothing is bound yet, and the first read came while the target was
    /// away from the front. A selection a later read sees may be one made
    /// since, so none is the person's choice.
    Away,
    Anchored(Anchor),
    /// No element is bound: the first read found nothing that takes text or
    /// got no answer. A paste route then checks only its pin. The keys route
    /// still needs a text field each time it posts.
    Unavailable,
}

impl Anchoring {
    /// Anchors to the element found by the first read that succeeds. A later
    /// read before any text only moves the expected caret, and only within
    /// that element. A busy app that misses one read can still anchor later.
    pub(super) fn start(&mut self, focus: Result<Focus, Refusal>, field: &RecordingField) {
        match (&mut *self, focus) {
            (Self::Anchored(anchor), Ok(focus)) => anchor.refresh(&focus),
            // A selection the first read sees is the person's to replace. A
            // read after one that failed, or came from behind, may see a
            // selection made since.
            (Self::Pending, Ok(focus)) => {
                let chosen = focus.selection().filter(|selection| selection.len > 0);
                if let Some(selection) = chosen {
                    field.set_chosen(selection);
                }
                *self = Self::Anchored(Anchor {
                    chosen: Cell::new(chosen),
                    ..Anchor::bind(focus, field)
                });
            }
            (Self::Away | Self::Unavailable, Ok(focus)) => {
                *self = Self::Anchored(Anchor::bind(focus, field));
            }
            (Self::Pending | Self::Away, Err(refusal)) => {
                tracing::info!(
                    reason = refusal.reason(),
                    "no element bound as the press started"
                );
                *self = Self::Unavailable;
            }
            (Self::Anchored(_) | Self::Unavailable, Err(_)) => {}
        }
    }

    pub(super) fn spend_first_read(&mut self) {
        if let Self::Pending = self {
            *self = Self::Away;
        }
    }

    /// Refuses when `post` would land away from the text typed last. Waits
    /// for the app to apply that text first.
    pub(super) fn check(
        &mut self,
        post: Post,
        unsettable: caret::UnsettableSelection,
    ) -> Result<(), DeliveryError> {
        match post {
            Post::Segment => self.before_typing(unsettable),
            Post::ClosingSpace => self.before_closing_space(unsettable),
            Post::Return => self.before_return(unsettable),
        }
    }

    fn before_typing(
        &mut self,
        unsettable: caret::UnsettableSelection,
    ) -> Result<(), DeliveryError> {
        match self {
            Self::Anchored(anchor) => anchor.check(Post::Segment, unsettable),
            Self::Pending | Self::Away => {
                *self = Self::Unavailable;
                Ok(())
            }
            Self::Unavailable => Ok(()),
        }
    }

    /// The route still checks the target when the field was unavailable.
    fn before_return(
        &mut self,
        unsettable: caret::UnsettableSelection,
    ) -> Result<(), DeliveryError> {
        match self {
            Self::Anchored(anchor) => anchor.check(Post::Return, unsettable),
            Self::Pending | Self::Away => Err(DeliveryError::TargetUnverified),
            Self::Unavailable => Ok(()),
        }
    }

    /// Refuses unless a read caret sits right after the typed text with
    /// nothing selected. A terminal gets a segment's check.
    fn before_closing_space(
        &mut self,
        unsettable: caret::UnsettableSelection,
    ) -> Result<(), DeliveryError> {
        match self {
            Self::Anchored(anchor) => anchor.check(Post::ClosingSpace, unsettable),
            Self::Pending | Self::Away | Self::Unavailable => Err(DeliveryError::TargetUnverified),
        }
    }

    /// The element and its caret offset, while the caret rests where the
    /// next segment types.
    pub(super) fn resting_caret(
        &self,
        process: u32,
        deadline: Instant,
    ) -> Option<(arc::R<ax::UiElement>, cf::Index)> {
        match self {
            Self::Anchored(anchor) => anchor.resting_caret(deadline),
            Self::Pending | Self::Away => {
                let focus = caret::read_focus(process, deadline).ok()?;
                let selection = focus.selection().filter(|selection| selection.len == 0)?;
                Some((focus.element, selection.loc))
            }
            Self::Unavailable => None,
        }
    }

    pub(super) fn after_typing(&mut self, text: &str, observation: Observation) {
        if let Self::Anchored(anchor) = self {
            anchor.after_typing(text, observation);
        }
    }

    pub(super) fn after_composing(&mut self, text: &str) {
        if let Self::Anchored(anchor) = self {
            anchor.watch = None;
            if let Some(track) = &mut anchor.caret {
                track.after_composing(text);
            }
        }
    }

    /// The words were marked until just now, which places the caret better
    /// than the one Accessibility shows. Only the field is checked.
    pub(super) fn caret_follows_composition(&mut self) {
        if let Self::Anchored(anchor) = self {
            anchor.caret = None;
        }
    }

    pub(super) fn insertion_pending(&mut self) -> bool {
        match self {
            Self::Anchored(anchor) => anchor.watch.as_mut().is_some_and(Watch::poll_pending),
            _ => false,
        }
    }

    pub(super) fn after_closing_space(&mut self, space: &str) {
        if let Self::Anchored(anchor) = self {
            anchor.after_closing_space(space);
        }
    }

    /// The last look before text or a Return posts. A bound element must
    /// still hold focus and meet the caret rule its earlier check applied.
    /// An unbound press is offered the element read here, so one that
    /// answered only now still keeps later text. Its Return refuses.
    pub(super) fn look(
        &self,
        focus: Result<Focus, Refusal>,
        post: Post,
        deadline: Instant,
    ) -> Result<Option<LastLook>, DeliveryError> {
        match (self, focus) {
            (Self::Anchored(anchor), Ok(focus)) => anchor.look(&focus, post, deadline),
            (Self::Anchored(_), Err(refusal)) => Err(target_changed(refusal.reason())),
            // A Return lands only where the press typed, so it never binds.
            (Self::Pending | Self::Away | Self::Unavailable, _) if post == Post::Return => {
                Err(DeliveryError::TargetUnverified)
            }
            (Self::Pending | Self::Away | Self::Unavailable, Ok(focus)) => {
                Ok(Some(LastLook::Bind(focus)))
            }
            (Self::Pending | Self::Away | Self::Unavailable, Err(refusal)) => {
                Err(refusal.into_error())
            }
        }
    }

    /// A field found holding a selection binds the press, but refuses the
    /// post: the words wait for that field to show a bare caret.
    pub(super) fn accept(
        &mut self,
        look: LastLook,
        field: &RecordingField,
    ) -> Result<(), DeliveryError> {
        match (&mut *self, look) {
            (Self::Anchored(anchor), LastLook::Caret(caret)) => anchor.follow(caret),
            (Self::Anchored(anchor), LastLook::Highlight(fixed_caret)) => {
                anchor.see_highlight(fixed_caret);
            }
            (Self::Pending | Self::Away | Self::Unavailable, LastLook::Bind(focus)) => {
                let selected = focus.selection().is_some_and(|selection| selection.len > 0);
                *self = Self::Anchored(Anchor::bind(focus, field));
                if selected {
                    return Err(text_selected());
                }
            }
            (Self::Anchored(_), LastLook::Bind(_))
            | (
                Self::Pending | Self::Away | Self::Unavailable,
                LastLook::Caret(_) | LastLook::Highlight(_),
            ) => {}
        }
        Ok(())
    }

    /// True once typing moved to a bare caret the person put elsewhere in
    /// the bound element.
    pub(super) fn follow_caret(
        &mut self,
        focus: Result<Focus, Refusal>,
    ) -> Result<bool, DeliveryError> {
        match (self, focus) {
            (Self::Anchored(anchor), Ok(focus)) => anchor.follow_caret(&focus),
            (Self::Anchored(_), Err(refusal)) => Err(target_changed(refusal.reason())),
            (Self::Pending | Self::Away | Self::Unavailable, _) => Ok(false),
        }
    }

    pub(super) fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }

    pub(super) fn check_submission(&self, deadline: Instant) -> Result<(), DeliveryError> {
        let Self::Anchored(anchor) = self else {
            return Ok(());
        };
        // A browser can accept a completion before it reports a selection.
        match element::is_address_bar(&anchor.element, &anchor.application, deadline) {
            Ok(true) => Err(DeliveryError::SubmissionUnverified),
            Ok(false) => Ok(()),
            Err(reason) => {
                tracing::debug!(reason, "could not identify address bar");
                Ok(())
            }
        }
    }
}

/// What a last look learned about the element.
pub(super) enum LastLook {
    /// The element an unbound press types into.
    Bind(Focus),
    /// Where the bound element's caret sits, which an app's correction of
    /// earlier text may have moved.
    Caret(cf::Index),
    Highlight(cf::Index),
}

pub struct Anchor {
    application: arc::R<ax::UiElement>,
    element: arc::R<ax::UiElement>,
    watch: Option<Watch>,
    caret: Option<CaretTrack>,
    /// The selection the press's first read saw, which the person chose to
    /// dictate over. The first text types over it, and over no other. Any
    /// other selection or caret the anchor reads before then ends the choice.
    chosen: Cell<Option<cf::Range>>,
}

#[derive(Clone, Copy)]
pub(super) enum Observation {
    OnNextPost,
    Background(FocusLoss),
}

#[derive(Clone, Copy)]
pub(super) enum FocusLoss {
    Recheck,
    Stop,
}

/// What a press is about to post.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Post {
    Segment,
    ClosingSpace,
    /// The person's Return, owed after the text.
    Return,
}

impl Post {
    fn continues(self) -> bool {
        self != Self::ClosingSpace
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CaretTrack {
    expected: Option<cf::Index>,
    /// The end of the text typed last. `None` before the first segment.
    ending: Option<String>,
    tracking: Tracking,
}

#[derive(Debug, PartialEq, Eq)]
enum Tracking {
    /// Holds the caret's offset before the first segment, until a check
    /// judges it.
    Untested(cf::Index),
    FixedCaret(cf::Index),
    /// The caret moves with typed text, so it shows where typing goes.
    Caret,
    /// The field reports a fixed caret and cannot set its selection.
    Field,
    /// VS Code's Accessibility caret can stay put as marked text lands. The
    /// next segment starts from the caret it finds then. A Return still needs
    /// the caret after the words.
    Composed,
}

impl CaretTrack {
    fn shown_by(focus: &Focus) -> Option<Self> {
        match focus.shown {
            ShownCaret::Selection(selection) => Some(Self::new(selection.loc)),
            ShownCaret::Highlight(fixed_caret) => Some(Self::from_highlight(fixed_caret)),
            ShownCaret::Element | ShownCaret::Unknown => None,
        }
    }

    /// Returning to the starting offset must not disable caret tracking.
    fn check_landed(
        &mut self,
        seen: Seen,
        settled: Settled,
        insertion: Post,
    ) -> Result<(), DeliveryError> {
        if seen == Seen::Caret {
            self.tracking = Tracking::Caret;
            if settled == Settled::Fixed {
                return Err(caret_moved("caret back at its start after it moved"));
            }
        }
        self.settle(settled, insertion)
    }

    fn verdict_with(
        &self,
        ending: &str,
        selection: cf::Range,
        insertion: Post,
        text_before: impl FnOnce() -> Option<String>,
        field_length: impl FnOnce() -> Option<i64>,
    ) -> Verdict {
        let at_expected = self.expected == Some(selection.loc);
        if selection.len == 0 && self.tracking == Tracking::FixedCaret(selection.loc) {
            return Verdict::Fixed;
        }
        // The same ending may already sit before the first post.
        if selection.len == 0 && self.is_unconfirmed_start(selection.loc) {
            return Verdict::Behind(selection.loc);
        }
        let before = (insertion.continues() && selection.len == 0 && !at_expected)
            .then(text_before)
            .flatten();
        let field_length = (insertion == Post::Segment && selection.len > 0 && at_expected)
            .then(field_length)
            .flatten();
        judge(
            self.expected,
            ending,
            selection,
            insertion,
            before.as_deref(),
            field_length,
        )
    }

    fn new(caret: cf::Index) -> Self {
        Self {
            expected: Some(caret),
            ending: None,
            tracking: Tracking::Untested(caret),
        }
    }

    fn from_highlight(fixed_caret: cf::Index) -> Self {
        Self {
            expected: None,
            ending: None,
            tracking: Tracking::FixedCaret(fixed_caret),
        }
    }

    fn see_highlight(&mut self) {
        if let Tracking::Untested(start) = self.tracking {
            self.tracking = Tracking::FixedCaret(start);
        }
    }

    fn landed(&mut self, caret: cf::Index) {
        self.expected = Some(caret);
        if let Tracking::Untested(_) | Tracking::FixedCaret(_) = self.tracking {
            self.tracking = Tracking::Caret;
        }
    }

    fn is_unconfirmed_start(&self, caret: cf::Index) -> bool {
        self.expected != Some(caret) && self.tracking == Tracking::Untested(caret)
    }

    fn short_error(&self, caret: cf::Index) -> DeliveryError {
        if self.is_unconfirmed_start(caret) {
            // The caller follows CaretMoved, which could submit a draft after Undo.
            return DeliveryError::TargetUnverified;
        }
        self.moved_error("caret short of the typed text")
    }

    fn ending_before(&self, insertion: Post) -> Option<&str> {
        let goes_anywhere = insertion == Post::Segment && self.tracking == Tracking::Composed;
        self.ending.as_deref().filter(|_| !goes_anywhere)
    }

    fn moved_error(&self, reason: &'static str) -> DeliveryError {
        if self.tracking == Tracking::Composed {
            // The caller follows CaretMoved, which could submit an older draft.
            return DeliveryError::TargetUnverified;
        }
        caret_moved(reason)
    }

    fn settle(&mut self, settled: Settled, insertion: Post) -> Result<(), DeliveryError> {
        match settled {
            Settled::After(caret) => self.landed(caret),
            Settled::Fixed => {}
            Settled::Unsettable(caret)
                if insertion.continues() && self.is_unconfirmed_start(caret) =>
            {
                tracing::info!("caret stays put as text lands; only the field is checked");
                self.tracking = Tracking::Field;
            }
            Settled::Short(caret) | Settled::Unsettable(caret) => {
                return Err(self.short_error(caret));
            }
            Settled::Moved(reason) => return Err(self.moved_error(reason)),
            Settled::Selected => return Err(text_selected()),
            Settled::Highlighted => self.see_highlight(),
            Settled::Left => return Err(target_changed("another element took focus")),
            Settled::Unknown(reason) if insertion == Post::ClosingSpace => {
                tracing::info!(reason, "insertion point unreadable; the space is not typed");
                return Err(DeliveryError::TargetUnverified);
            }
            Settled::Unknown(reason) => {
                tracing::debug!(reason, "insertion point unreadable; typing goes on");
            }
        }
        Ok(())
    }

    /// Where a caret the person moved leaves typing: `None` while typing goes
    /// on as before, in a field whose caret stays put or with the caret back
    /// after the typed text.
    fn moved_to(&self, selection: cf::Range) -> Result<Option<cf::Index>, DeliveryError> {
        if selection.len > 0 {
            return Err(text_selected());
        }
        if self.expected == Some(selection.loc)
            || self.tracking == Tracking::Field
            || self.tracking == Tracking::FixedCaret(selection.loc)
        {
            return Ok(None);
        }
        if self.is_unconfirmed_start(selection.loc) {
            return Err(DeliveryError::TargetUnverified);
        }
        Ok(Some(selection.loc))
    }

    fn restart(&mut self, caret: cf::Index, ending: String) {
        self.expected = Some(caret);
        self.ending = Some(ending);
        match &mut self.tracking {
            Tracking::Untested(start) => *start = caret,
            Tracking::FixedCaret(_) => self.tracking = Tracking::Caret,
            Tracking::Caret | Tracking::Field | Tracking::Composed => {}
        }
    }

    /// Ends on this segment's text alone once it is long enough to mark a
    /// place, since an app may fix earlier text, as `dont` → `don't`. Short
    /// paced posts extend the previous ending instead. Returns what a watch
    /// needs to see it land, unless only the field is checked.
    fn after_typing(&mut self, text: &str) -> Option<(cf::Index, &str, FirstCheck)> {
        self.expected = self.expected.map(|caret| advanced(caret, text));
        let next = if text.encode_utf16().count() < MIN_ENDING_UNITS {
            ending_after(self.ending.as_deref(), text)
        } else {
            ending_of(text)
        };
        let first_check = self.first_check();
        let ending = self.ending.insert(next);
        Some((self.expected?, ending, first_check?))
    }

    fn first_check(&self) -> Option<FirstCheck> {
        match self.tracking {
            Tracking::Untested(_) | Tracking::FixedCaret(_) => Some(FirstCheck::EndsUnsettable),
            Tracking::Caret => Some(FirstCheck::KeepsPolling),
            Tracking::Field | Tracking::Composed => None,
        }
    }

    fn after_composing(&mut self, text: &str) {
        self.expected = self.expected.map(|caret| advanced(caret, text));
        self.ending = Some(ending_after(self.ending.as_deref(), text));
        self.tracking = Tracking::Composed;
    }

    /// A lone space would match any caret after a space, so it extends the
    /// segment's ending.
    fn after_closing_space(&mut self, space: &str) -> Option<(cf::Index, FirstCheck)> {
        self.expected = self.expected.map(|caret| advanced(caret, space));
        self.ending = Some(ending_after(self.ending.as_deref(), space));
        Some((self.expected?, self.first_check()?))
    }
}

impl Anchor {
    fn bind(focus: Focus, field: &RecordingField) -> Self {
        field
            .element
            .get_or_init(|| Mutex::new(focus.element.clone()));
        let caret = CaretTrack::shown_by(&focus);
        Self {
            application: focus.application,
            element: focus.element,
            watch: None,
            caret,
            chosen: Cell::new(None),
        }
    }

    /// The user may have typed or clicked between the press and its first
    /// segment, so the caret is read again then.
    fn refresh(&mut self, focus: &Focus) {
        if !self.element.equal(&focus.element) {
            return;
        }
        self.sees(focus.selection());
        let typed = matches!(&self.caret, Some(track) if track.ending.is_some());
        if !typed && let Some(track) = CaretTrack::shown_by(focus) {
            self.caret = Some(track);
        }
    }

    /// Where typing continues. Before any text, the track starts again from
    /// this caret, as `refresh` does. A field whose first selection read
    /// failed is tracked from the first caret it shows.
    fn follow(&mut self, caret: cf::Index) {
        match &mut self.caret {
            Some(track) if track.ending.is_some() && track.tracking != Tracking::Composed => {
                track.landed(caret);
            }
            Some(_) | None => self.caret = Some(CaretTrack::new(caret)),
        }
    }

    fn see_highlight(&mut self, fixed_caret: cf::Index) {
        match &mut self.caret {
            Some(track) if track.ending.is_some() => track.see_highlight(),
            Some(_) | None => self.caret = Some(CaretTrack::from_highlight(fixed_caret)),
        }
    }

    fn after_typing(&mut self, text: &str, observation: Observation) {
        let Some(track) = self
            .caret
            .as_mut()
            .filter(|track| track.tracking != Tracking::Composed)
        else {
            return;
        };
        let Some((expected, ending, first_check)) = track.after_typing(text) else {
            return;
        };
        let Observation::Background(on_loss) = observation else {
            return;
        };
        if self.watch.is_none() {
            self.watch = Watch::spawn(&self.element, on_loss)
                .inspect_err(|error| tracing::warn!(%error, "could not start caret observer"))
                .ok();
        }
        if let Some(watch) = &mut self.watch {
            watch.start(expected, ending, first_check);
        }
    }

    fn after_closing_space(&mut self, space: &str) {
        let Some(track) = self
            .caret
            .as_mut()
            .filter(|track| track.tracking != Tracking::Composed)
        else {
            return;
        };
        let Some((expected, first_check)) = track.after_closing_space(space) else {
            return;
        };
        if let Some(watch) = &mut self.watch {
            watch.start(expected, space, first_check);
        }
    }

    fn check(
        &mut self,
        insertion: Post,
        unsettable: caret::UnsettableSelection,
    ) -> Result<(), DeliveryError> {
        // Waiting on the watch and checking the caret share one budget.
        // The route still checks the target immediately before posting.
        let deadline = Instant::now() + CATCH_UP_BUDGET;
        let insertion = match insertion {
            Post::ClosingSpace => self.closing_post(deadline)?,
            Post::Segment | Post::Return => insertion,
        };
        let result = self.check_position(insertion, unsettable, deadline);
        if let Some(track) = &self.caret
            && track.tracking == Tracking::Field
        {
            self.watch = None;
        }
        result
    }

    fn check_position(
        &mut self,
        insertion: Post,
        unsettable: caret::UnsettableSelection,
        deadline: Instant,
    ) -> Result<(), DeliveryError> {
        let tracked = self
            .caret
            .as_ref()
            .and_then(|track| Some((track, track.ending_before(insertion)?)));
        let Some((track, ending)) = tracked else {
            return self.check_element(deadline);
        };
        let evidence = self.watch.as_mut().map(Watch::finish);
        let started = Instant::now();
        let observe = |known_unsettable, deadline| {
            self.observe(
                track,
                ending,
                insertion,
                unsettable,
                known_unsettable,
                deadline,
            )
        };
        let settled = match evidence {
            Some((Evidence::FocusLost, _)) => {
                return Err(target_changed("focus left during automatic submission"));
            }
            Some((Evidence::Landed(seen), _)) => {
                return self.check_landed_with(seen, insertion, |anchor, track, ending| {
                    anchor.observe(track, ending, insertion, unsettable, false, deadline)
                });
            }
            Some((Evidence::Unsettable, _)) => observe(true, deadline).into_unsettable(),
            None if track.tracking == Tracking::Field && insertion.continues() => {
                return self.check_element(deadline);
            }
            Some((Evidence::Unconfirmed, _)) | None => {
                let first =
                    matches!(track.tracking, Tracking::Untested(_)) && insertion.continues();
                poll_caret(
                    deadline,
                    evidence.map(|(_, end)| end),
                    |end| {
                        first
                            .then(|| element::is_selection_settable(&self.element, end).ok())
                            .flatten()
                    },
                    observe,
                )
            }
        };
        // Past one poll, the app was still applying the last segment.
        let waited = started.elapsed();
        if waited >= POLL_INTERVAL {
            tracing::debug!(
                waited_ms = waited.as_millis(),
                "waited for the last segment to land"
            );
        }
        self.caret
            .as_mut()
            .expect("checked caret")
            .settle(settled, insertion)
    }

    /// Observes before marking the caret as moving.
    /// Otherwise, undoing to a start after matching words passes as landed.
    fn check_landed_with(
        &mut self,
        seen: Seen,
        insertion: Post,
        observe: impl FnOnce(&Self, &CaretTrack, &str) -> Settled,
    ) -> Result<(), DeliveryError> {
        let track = self.caret.as_ref().expect("watched caret");
        let ending = track.ending.as_deref().expect("a watch follows typed text");
        let settled = observe(self, track, ending);
        self.caret
            .as_mut()
            .expect("watched caret")
            .check_landed(seen, settled, insertion)
    }

    fn look(
        &self,
        focus: &Focus,
        insertion: Post,
        deadline: Instant,
    ) -> Result<Option<LastLook>, DeliveryError> {
        self.look_with(
            focus,
            insertion,
            deadline,
            || element::is_selection_settable(&self.element, deadline),
            |selection| self.confirm(selection, deadline),
        )
    }

    fn look_with(
        &self,
        focus: &Focus,
        insertion: Post,
        deadline: Instant,
        settable: impl FnOnce() -> Result<bool, &'static str>,
        confirm: impl FnOnce(cf::Range) -> Result<(), DeliveryError>,
    ) -> Result<Option<LastLook>, DeliveryError> {
        if !self.element.equal(&focus.element) {
            return Err(target_changed("another element took focus"));
        }
        self.sees(focus.selection());
        if let ShownCaret::Highlight(fixed_caret) = focus.shown {
            return Ok(Some(LastLook::Highlight(fixed_caret)));
        }
        if let Some(selection) = focus.selection().filter(|selection| selection.len > 0)
            && !self.may_type_over(selection, insertion)
        {
            return Err(text_selected());
        }
        let Some(track) = &self.caret else {
            return Ok(focus
                .selection()
                .map(|selection| LastLook::Caret(selection.loc)));
        };
        let selection = focus
            .selection()
            .ok_or_else(|| target_changed("the field stopped showing its caret"))?;
        let Some(ending) = track.ending_before(insertion) else {
            return Ok(Some(LastLook::Caret(selection.loc)));
        };
        let tracks_field = track.tracking == Tracking::Field;
        if tracks_field {
            if selection.len > 0 {
                return Err(text_selected());
            }
            if insertion.continues() {
                return Ok(None);
            }
            if settable() == Ok(false) {
                confirm(selection)?;
                return Ok(None);
            }
        }
        match self.verdict(track, ending, selection, insertion, deadline) {
            Verdict::Continues(caret) => {
                // Any read after the selection's gives the user time to move
                // it: the settability question, a selection, or a caret off
                // the expected offset, which make the verdict read more.
                if tracks_field || selection.len > 0 || track.expected != Some(caret) {
                    confirm(selection)?;
                }
                Ok(Some(LastLook::Caret(caret)))
            }
            Verdict::Fixed => Ok(None),
            Verdict::Behind(caret) => Err(track.short_error(caret)),
            Verdict::Moved(reason) => Err(track.moved_error(reason)),
            Verdict::Selected => Err(text_selected()),
        }
    }

    fn may_type_over(&self, selection: cf::Range, insertion: Post) -> bool {
        if insertion == Post::ClosingSpace {
            return false;
        }
        match &self.caret {
            // Only inline completions pass the selection check that follows.
            Some(CaretTrack {
                ending: Some(_),
                tracking,
                ..
            }) => *tracking != Tracking::Composed,
            Some(CaretTrack { ending: None, .. }) | None => self.chosen.get() == Some(selection),
        }
    }

    fn sees(&self, selection: Option<cf::Range>) {
        if self.chosen.get() != selection {
            self.chosen.set(None);
        }
    }

    /// Reads the element's selection. One the person changed ends their
    /// choice, even when only the ghost looked.
    fn see_selection(&self, deadline: Instant) -> Result<cf::Range, &'static str> {
        let selection = element::selection(&self.element, deadline)?;
        self.sees(Some(selection));
        Ok(selection)
    }

    /// A field keeps answering reads after focus or its selection moves on.
    /// So the selection is read again, then focus, and neither may have
    /// changed.
    fn confirm(&self, selection: cf::Range, deadline: Instant) -> Result<(), DeliveryError> {
        let now = self.see_selection(deadline).map_err(target_changed)?;
        if (now.loc, now.len) != (selection.loc, selection.len) {
            return Err(caret_moved("selection changed during the last look"));
        }
        match self.holds_focus(deadline) {
            Ok(true) => Ok(()),
            Ok(false) => Err(target_changed("another element took focus")),
            Err(reason) => Err(target_changed(reason)),
        }
    }

    fn follow_caret(&mut self, focus: &Focus) -> Result<bool, DeliveryError> {
        if !self.element.equal(&focus.element) {
            return Err(target_changed("another element took focus"));
        }
        let Some(track) = &self.caret else {
            return Ok(false);
        };
        if matches!(focus.shown, ShownCaret::Highlight(_)) {
            return Ok(false);
        }
        let selection = focus
            .selection()
            .ok_or_else(|| target_changed("the field stopped showing its caret"))?;
        let Some(caret) = track.moved_to(selection)? else {
            return Ok(false);
        };
        let deadline = Instant::now() + CATCH_UP_BUDGET;
        // A caret still moving may be an app applying the last segment.
        self.confirm(selection, deadline)?;
        let units = caret.min(cf::Index::try_from(ENDING_UNITS).unwrap_or(cf::Index::MAX));
        let ending = self
            .text_before(caret, units, deadline)
            .ok_or_else(|| caret_moved("the text before the caret is unreadable"))?;
        if let Some(track) = &mut self.caret {
            track.restart(caret, ending);
        }
        Ok(true)
    }

    fn closing_post(&self, deadline: Instant) -> Result<Post, DeliveryError> {
        // Nothing shows where the space would go.
        let Some(track) = &self.caret else {
            return Err(DeliveryError::TargetUnverified);
        };
        if element::is_selection_settable(&self.element, deadline) == Ok(false) {
            return Ok(Post::Segment);
        }
        if track.ending.is_none() {
            return Err(DeliveryError::TargetUnverified);
        }
        Ok(Post::ClosingSpace)
    }

    fn resting_caret(&self, deadline: Instant) -> Option<(arc::R<ax::UiElement>, cf::Index)> {
        let track = self.caret.as_ref()?;
        let focused = element::focused_element(&self.application, deadline).ok()?;
        if !self.element.equal(&focused) {
            return None;
        }
        // A selection, inline completions included, hides the ghost so it
        // never covers highlighted text.
        let selection = self.see_selection(deadline).ok()?;
        if selection.len != 0 {
            return None;
        }
        if track.expected == Some(selection.loc) {
            return Some((focused, selection.loc));
        }
        // If the app changed the typed text's length, its ending still marks
        // where typing continues.
        let ending = track.ending.as_deref()?;
        let before = self.text_before(selection.loc, units_of(ending), deadline);
        marks_place(ending, before.as_deref()).then_some((focused, selection.loc))
    }

    fn observe(
        &self,
        track: &CaretTrack,
        ending: &str,
        insertion: Post,
        unsettable: caret::UnsettableSelection,
        known_unsettable: bool,
        deadline: Instant,
    ) -> Settled {
        match self.holds_focus(deadline) {
            Ok(true) => {}
            Ok(false) => return Settled::Left,
            Err(reason) => return Settled::Unknown(reason),
        }
        let selection = match self.see_selection(deadline) {
            Ok(selection) => selection,
            Err(reason) => return Settled::Unknown(reason),
        };
        if unsettable
            .highlight(selection, || {
                if known_unsettable {
                    Some(false)
                } else {
                    element::is_selection_settable(&self.element, deadline).ok()
                }
            })
            .is_some()
        {
            return Settled::Highlighted;
        }
        Settled::from(self.verdict(track, ending, selection, insertion, deadline))
    }

    fn verdict(
        &self,
        track: &CaretTrack,
        ending: &str,
        selection: cf::Range,
        insertion: Post,
        deadline: Instant,
    ) -> Verdict {
        track.verdict_with(
            ending,
            selection,
            insertion,
            || self.text_before(selection.loc, units_of(ending), deadline),
            || element::field_length(&self.element, deadline).ok(),
        )
    }

    fn check_element(&self, deadline: Instant) -> Result<(), DeliveryError> {
        match self.holds_focus(deadline) {
            Ok(true) => Ok(()),
            Ok(false) => Err(target_changed("another element took focus")),
            Err(reason) => {
                tracing::debug!(reason, "focus unreadable; typing goes on");
                Ok(())
            }
        }
    }

    fn holds_focus(&self, deadline: Instant) -> Result<bool, &'static str> {
        element::focused_element(&self.application, deadline)
            .map(|focused| self.element.equal(&focused))
    }

    fn text_before(&self, caret: cf::Index, units: cf::Index, deadline: Instant) -> Option<String> {
        if units == 0 {
            return Some(String::new());
        }
        if caret < units {
            return None;
        }
        element::limit(&self.element, deadline).ok()?;
        element::string_for_range(&self.element, caret - units, units)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The caret sits right after the typed text, at this offset.
    Continues(cf::Index),
    /// The caret sits short of the typed text, at this offset. The app may
    /// still be applying it.
    Behind(cf::Index),
    Fixed,
    /// The caret moved inside the field, away from the typed text.
    Moved(&'static str),
    /// Text is selected, which typing would replace.
    Selected,
}

fn selection_end(selection: cf::Range) -> Option<i64> {
    i64::try_from(selection.loc.checked_add(selection.len)?).ok()
}

fn judge(
    expected_caret: Option<cf::Index>,
    ending: &str,
    selection: cf::Range,
    insertion: Post,
    before: Option<&str>,
    field_length: Option<i64>,
) -> Verdict {
    let at_expected = expected_caret == Some(selection.loc);
    if at_expected && selection.len == 0 {
        return Verdict::Continues(selection.loc);
    }
    if insertion != Post::Segment && selection.len > 0 {
        return Verdict::Selected;
    }
    // Inline completion selects from the caret to the field's end. The next
    // segment types over it.
    if at_expected && selection_end(selection).is_some_and(|end| field_length == Some(end)) {
        return Verdict::Continues(selection.loc);
    }
    if selection.len > 0 {
        return Verdict::Selected;
    }
    // A short ending can repeat elsewhere, so the closing space never
    // follows the ending to a new offset.
    if insertion.continues() && marks_place(ending, before) {
        return Verdict::Continues(selection.loc);
    }
    if expected_caret.is_some_and(|expected| selection.loc < expected) {
        return Verdict::Behind(selection.loc);
    }
    Verdict::Moved("caret moved")
}

/// Whether `before`, the text before a caret, shows the typed text ends
/// there. Short endings can match unrelated spots in the field.
fn marks_place(ending: &str, before: Option<&str>) -> bool {
    ending.encode_utf16().count() >= MIN_ENDING_UNITS && before == Some(ending)
}

fn units_of(text: &str) -> cf::Index {
    cf::Index::try_from(text.encode_utf16().count()).unwrap_or(cf::Index::MAX)
}

/// Typing replaces any selection, so the caret lands after the typed units.
fn advanced(caret: cf::Index, text: &str) -> cf::Index {
    caret.saturating_add(units_of(text))
}

fn ending_after(previous: Option<&str>, text: &str) -> String {
    ending_of(&format!("{}{text}", previous.unwrap_or_default()))
}

/// The last units of `text`, decoded like a field read that starts mid-pair.
fn ending_of(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = units.len().saturating_sub(ENDING_UNITS);
    element::decode(units[start..].iter().copied())
}

#[derive(Debug, PartialEq, Eq)]
enum Settled {
    After(cf::Index),
    Short(cf::Index),
    Unsettable(cf::Index),
    Fixed,
    Moved(&'static str),
    Selected,
    Highlighted,
    Left,
    /// Every read failed, which is no sign the caret moved.
    Unknown(&'static str),
}

impl From<Verdict> for Settled {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Continues(caret) => Self::After(caret),
            Verdict::Behind(caret) => Self::Short(caret),
            Verdict::Fixed => Self::Fixed,
            Verdict::Moved(reason) => Self::Moved(reason),
            Verdict::Selected => Self::Selected,
        }
    }
}

impl Settled {
    fn into_unsettable(self) -> Self {
        match self {
            Self::Short(caret) => Self::Unsettable(caret),
            other => other,
        }
    }
}

fn poll_caret(
    read_until: Instant,
    watch_deadline: Option<Instant>,
    settable: impl FnOnce(Instant) -> Option<bool>,
    mut observe: impl FnMut(bool, Instant) -> Settled,
) -> Settled {
    let poll_until = watch_deadline.map_or(read_until, |end| end.min(read_until));
    if poll_until > Instant::now() && settable(poll_until) == Some(false) {
        return observe(true, read_until).into_unsettable();
    }
    wait_for_caret(poll_until, || observe(false, read_until))
}

/// Polls until the caret sits after the typed text or clearly moved. Past
/// `deadline`, the last caret seen decides.
fn wait_for_caret(deadline: Instant, mut observe: impl FnMut() -> Settled) -> Settled {
    let mut short = None;
    loop {
        let settled = match observe() {
            Settled::Short(caret) => {
                short = Some(caret);
                Settled::Short(caret)
            }
            unknown @ Settled::Unknown(_) => short.map_or(unknown, Settled::Short),
            settled => return settled,
        };
        let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
        else {
            return settled;
        };
        std::thread::sleep(POLL_INTERVAL.min(remaining));
    }
}

pub(super) fn target_changed(reason: &'static str) -> DeliveryError {
    tracing::info!(reason, "insertion point left the field");
    DeliveryError::TargetChanged
}

fn text_selected() -> DeliveryError {
    tracing::info!("text selected in the field; the post is refused");
    DeliveryError::TextSelected
}

fn caret_moved(reason: &'static str) -> DeliveryError {
    tracing::info!(reason, "caret moved in the field; the post is refused");
    DeliveryError::CaretMoved
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caret(loc: cf::Index) -> cf::Range {
        cf::Range { loc, len: 0 }
    }

    #[test]
    fn a_bare_caret_at_the_expected_offset_continues() {
        assert_eq!(
            judge(Some(5), "", caret(5), Post::Segment, None, None),
            Verdict::Continues(5)
        );
    }

    #[test]
    fn only_a_segment_can_replace_an_inline_completion() {
        let suggestion = cf::Range { loc: 5, len: 3 };
        let verdict = |post: Post| judge(Some(5), "", suggestion, post, None, Some(8));
        assert_eq!(verdict(Post::Segment), Verdict::Continues(5));
        assert_eq!(verdict(Post::Return), Verdict::Selected);
        assert_eq!(verdict(Post::ClosingSpace), Verdict::Selected);
        assert_eq!(
            judge(Some(5), "", suggestion, Post::Segment, None, Some(9)),
            Verdict::Selected
        );
    }

    #[test]
    fn the_owed_space_never_resyncs_on_a_repeated_ending() {
        assert_eq!(
            judge(
                Some(9),
                " go",
                caret(12),
                Post::ClosingSpace,
                Some(" go"),
                None
            ),
            Verdict::Moved("caret moved")
        );
    }

    #[test]
    fn the_owed_space_needs_the_caret_seen_after_the_text() {
        assert!(
            typed_track()
                .settle(Settled::After(9), Post::ClosingSpace)
                .is_ok()
        );
        assert!(matches!(
            typed_track().settle(Settled::Unknown("no selection"), Post::ClosingSpace),
            Err(DeliveryError::TargetUnverified)
        ));
        assert!(matches!(
            typed_track().settle(Settled::Short(4), Post::ClosingSpace),
            Err(DeliveryError::CaretMoved)
        ));
    }

    #[test]
    fn the_owed_space_never_takes_a_caret_at_its_start_for_a_field_that_stays_put() {
        let mut track = first_segment_at(4);

        assert!(matches!(
            track.settle(Settled::Short(4), Post::ClosingSpace),
            Err(DeliveryError::TargetUnverified)
        ));
        assert_eq!(track.tracking, Tracking::Untested(4));
    }

    #[test]
    fn a_return_after_the_space_refuses_a_caret_moved_back_to_the_start() {
        let mut track = first_segment_at(4);

        assert!(track.settle(Settled::After(9), Post::ClosingSpace).is_ok());
        assert_eq!(track.tracking, Tracking::Caret);
        assert!(matches!(
            track.settle(Settled::Short(4), Post::Return),
            Err(DeliveryError::CaretMoved)
        ));
    }

    #[test]
    fn a_field_checked_only_for_focus_still_reads_the_caret_for_the_space() {
        // Pid 1 exposes no field, so every read fails.
        let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        }));

        assert!(matches!(
            anchoring.before_closing_space(caret::UnsettableSelection::Editable),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn a_segment_ends_on_its_own_text_and_the_space_on_the_segment() {
        let mut track = typed_track();
        track.after_typing(" go");
        assert_eq!(track.ending.as_deref(), Some(" go"));
        track.after_closing_space(" ");
        assert_eq!(track.ending.as_deref(), Some(" go "));
        assert_eq!(track.expected, Some(13));

        let long = "a".repeat(ENDING_UNITS);
        assert_eq!(
            ending_after(Some(&long), " ").encode_utf16().count(),
            ENDING_UNITS
        );
    }

    #[test]
    fn short_paced_posts_extend_the_ending_and_short_endings_never_mark_a_place() {
        let mut track = typed_track();
        track.after_typing(" ");
        assert_eq!(track.ending.as_deref(), Some("hello "));
        track.after_typing("a");
        assert_eq!(track.ending.as_deref(), Some("hello a"));

        assert_eq!(
            judge(Some(5), " ", caret(10), Post::Segment, Some(" "), None),
            Verdict::Moved("caret moved")
        );
        assert_eq!(
            judge(Some(5), "he", caret(10), Post::Segment, Some("he"), None),
            Verdict::Moved("caret moved")
        );
    }

    #[test]
    fn only_a_successful_streamed_key_post_with_a_tracked_caret_starts_a_watch() {
        use super::super::{DeliveryOutcome, tests::keys};

        let destination = keys();
        let streaming = Observation::Background(FocusLoss::Recheck);
        let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack::new(4)));
        let refused = destination.record_insertion(
            "go",
            Err(DeliveryError::TextSelected),
            streaming,
            &mut anchoring,
        );
        assert!(matches!(refused, Err(DeliveryError::TextSelected)));
        let Anchoring::Anchored(anchor) = anchoring else {
            unreachable!()
        };
        assert!(anchor.watch.is_none());
        assert_eq!(anchor.caret, Some(CaretTrack::new(4)));

        for (observation, tracking, watched) in [
            (Observation::OnNextPost, Tracking::Caret, false),
            (streaming, Tracking::Field, false),
            (streaming, Tracking::Untested(9), true),
            (streaming, Tracking::Caret, true),
        ] {
            let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack {
                tracking,
                ..CaretTrack::new(9)
            }));
            destination
                .record_insertion(
                    " go",
                    Ok(DeliveryOutcome::Inserted),
                    observation,
                    &mut anchoring,
                )
                .unwrap();
            let Anchoring::Anchored(anchor) = &anchoring else {
                unreachable!()
            };
            assert_eq!(anchor.watch.is_some(), watched);
            assert_eq!(anchor.caret.as_ref().unwrap().expected, Some(12));
            anchoring.after_closing_space(" ");
            assert_eq!(
                matches!(
                    anchoring,
                    Anchoring::Anchored(Anchor { watch: Some(_), .. })
                ),
                watched
            );
        }
    }

    #[test]
    fn a_length_change_resyncs_on_the_typed_ending() {
        assert_eq!(
            judge(
                Some(9),
                "lo there",
                caret(10),
                Post::Segment,
                Some("lo there"),
                None
            ),
            Verdict::Continues(10)
        );
        assert_eq!(
            judge(
                Some(9),
                "lo there",
                caret(10),
                Post::Segment,
                Some("o therex"),
                None
            ),
            Verdict::Moved("caret moved")
        );
    }

    #[test]
    fn an_empty_ending_marks_no_place() {
        assert_eq!(
            judge(Some(5), "", caret(2), Post::Segment, Some(""), None),
            Verdict::Behind(2)
        );
    }

    #[test]
    fn a_caret_short_of_the_text_may_still_catch_up() {
        assert_eq!(
            judge(Some(9), "there", caret(4), Post::Segment, None, None),
            Verdict::Behind(4)
        );
    }

    #[test]
    fn a_terminals_highlight_stops_no_post_and_moves_no_caret() {
        let mut anchor = typed_anchor();
        let highlight = || focus_shown(ShownCaret::Highlight(0));
        for post in [Post::Segment, Post::ClosingSpace, Post::Return] {
            assert!(matches!(
                anchor.look(&highlight(), post, soon()),
                Ok(Some(LastLook::Highlight(0)))
            ));
        }
        assert!(matches!(anchor.follow_caret(&highlight()), Ok(false)));

        let mut track = typed_track();
        assert!(track.settle(Settled::Highlighted, Post::Segment).is_ok());
        assert_eq!(track, typed_track());
        assert_eq!(anchor.caret, Some(typed_track()));
    }

    #[test]
    fn a_fixed_caret_after_a_highlight_authorizes_no_other_caret() {
        let mut anchor = anchor_with(CaretTrack::from_highlight(0));
        anchor.after_typing("open src", Observation::OnNextPost);
        let track = anchor.caret.as_ref().expect("a caret track");
        let fixed = anchor.verdict(track, "open src", caret(0), Post::Return, soon());
        let track = anchor.caret.as_mut().expect("a caret track");
        track
            .settle(Settled::from(fixed).into_unsettable(), Post::Return)
            .unwrap();

        for post in [Post::Segment, Post::ClosingSpace, Post::Return] {
            assert!(anchor.look(&focus(1, caret(0)), post, soon()).is_ok());
            assert!(matches!(
                anchor.look(&focus(1, caret(111)), post, soon()),
                Err(DeliveryError::CaretMoved)
            ));
        }
    }

    #[test]
    fn a_watched_landing_outweighs_an_earlier_highlight() {
        let mut anchor = anchor_with(first_segment_at(4));
        anchor.see_highlight(0);
        let track = anchor.caret.as_ref().expect("a caret track");
        assert_eq!(track.tracking, Tracking::FixedCaret(4));

        let landed =
            anchor.check_landed_with(Seen::Caret, Post::Return, |anchor, track, ending| {
                Settled::from(anchor.verdict(track, ending, caret(4), Post::Return, soon()))
            });

        assert!(matches!(landed, Err(DeliveryError::CaretMoved)));
        assert_eq!(anchor.caret.unwrap().tracking, Tracking::Caret);
    }

    #[test]
    fn an_undo_to_a_start_after_the_same_words_stops_the_return() {
        let mut track = CaretTrack::new(9);
        track.after_typing(" hello");
        let mut anchor = anchor_with(track);

        let landed = anchor.check_landed_with(Seen::Caret, Post::Return, |_, track, ending| {
            let before = || Some(" hello".to_owned());
            Settled::from(track.verdict_with(ending, caret(9), Post::Return, before, || None))
        });

        assert!(matches!(landed, Err(DeliveryError::CaretMoved)));
    }

    #[test]
    fn a_highlight_first_read_as_a_selection_marks_no_fixed_caret() {
        let selected = || focus_shown(ShownCaret::Selection(cf::Range { loc: 4, len: 3 }));
        let field = RecordingField::default();
        let mut refreshed = Anchor::bind(selected(), &field);
        refreshed.refresh(&focus_shown(ShownCaret::Highlight(0)));
        let mut looked = Anchor::bind(selected(), &field);
        looked.see_highlight(0);

        for mut anchor in [refreshed, looked] {
            anchor.after_typing("hello", Observation::OnNextPost);
            assert!(matches!(
                anchor.look(&focus(1, caret(4)), Post::Return, soon()),
                Err(DeliveryError::CaretMoved)
            ));
        }
    }

    #[test]
    fn a_cleared_highlight_needs_the_typed_text_before_the_caret() {
        let field = RecordingField::default();
        let mut press = Anchoring::Pending;
        press.start(Ok(focus_shown(ShownCaret::Highlight(0))), &field);
        press.after_typing("open src", Observation::OnNextPost);
        let Anchoring::Anchored(anchor) = &mut press else {
            panic!("a highlight binds the press");
        };
        let track = anchor.caret.as_mut().expect("a highlight keeps a track");
        let mut settle = |before| {
            let verdict = judge(
                track.expected,
                "open src",
                caret(8),
                Post::Return,
                before,
                None,
            );
            track.settle(Settled::from(verdict).into_unsettable(), Post::Return)
        };

        for unrelated in [Some("e deploy"), None] {
            assert!(matches!(settle(unrelated), Err(DeliveryError::CaretMoved)));
        }
        assert!(settle(Some("open src")).is_ok());
        assert_eq!(track.expected, Some(8));
    }

    #[test]
    fn a_highlight_first_seen_at_the_last_look_still_guards_the_return() {
        let field = RecordingField::default();
        let mut press = Anchoring::Pending;
        press.start(Ok(document(1)), &field);
        let look = press.look(
            Ok(focus_shown(ShownCaret::Highlight(0))),
            Post::Segment,
            soon(),
        );
        press.accept(look.unwrap().unwrap(), &field).unwrap();
        press.after_typing("open src", Observation::OnNextPost);

        let look = |loc| {
            let shown = ShownCaret::Selection(caret(loc));
            press.look(Ok(focus_shown(shown)), Post::Return, soon())
        };
        assert!(matches!(look(111), Err(DeliveryError::CaretMoved)));
        assert!(look(0).is_ok());
    }

    #[test]
    fn a_highlight_cleared_before_the_last_look_lets_only_a_fixed_caret_go_on() {
        let shows = |loc| focus_shown(ShownCaret::Selection(caret(loc)));
        let mut anchor = Anchor::bind(shows(4), &RecordingField::default());
        anchor.after_typing("hello", Observation::OnNextPost);
        let track = anchor.caret.as_mut().expect("a caret track");
        track
            .settle(Settled::Highlighted.into_unsettable(), Post::Segment)
            .unwrap();

        for post in [Post::Segment, Post::Return] {
            assert!(anchor.look(&shows(4), post, soon()).is_ok());
            assert!(matches!(
                anchor.look(&shows(111), post, soon()),
                Err(DeliveryError::CaretMoved)
            ));
        }
    }

    #[test]
    fn a_user_selection_stops_typing() {
        assert_eq!(
            judge(
                Some(5),
                "",
                cf::Range { loc: 2, len: 3 },
                Post::Segment,
                None,
                None
            ),
            Verdict::Selected
        );
    }

    #[test]
    fn the_first_text_types_only_over_a_selection_the_first_read_saw() {
        let selection = cf::Range { loc: 2, len: 3 };
        let cases = [
            (Anchoring::Pending, selection, true),
            (Anchoring::Pending, caret(5), false),
            // A read that answered late may see a selection made since.
            (Anchoring::Unavailable, selection, false),
            (Anchoring::Away, selection, false),
        ];
        for (mut anchoring, bound, replaces) in cases {
            anchoring.start(Ok(focus(1, bound)), &RecordingField::default());

            let looked = anchoring.look(Ok(focus(1, selection)), Post::Segment, soon());

            match looked {
                Ok(_) => assert!(replaces, "typed over a selection made later"),
                Err(error) => {
                    assert!(!replaces, "{error}");
                    assert!(matches!(error, DeliveryError::TextSelected));
                }
            }
        }
    }

    #[test]
    fn a_selection_refuses_the_first_post_but_binds_its_field() {
        let mut anchoring = Anchoring::Unavailable;
        let field = RecordingField::default();
        let Ok(Some(look)) = anchoring.look(
            Ok(focus(1, cf::Range { loc: 2, len: 3 })),
            Post::Segment,
            soon(),
        ) else {
            panic!("a text field answers the look");
        };

        assert_eq!(field.spot(&focus(2, caret(0))), Some(Spot::Offset(0)));
        assert!(matches!(
            anchoring.accept(look, &field),
            Err(DeliveryError::TextSelected)
        ));
        assert_eq!(field.spot(&focus(2, caret(0))), None);
        assert_eq!(field.spot(&focus(1, caret(5))), Some(Spot::Offset(5)));
        let elsewhere = anchoring.look(Ok(focus(2, caret(0))), Post::Segment, soon());
        assert!(matches!(elsewhere, Err(DeliveryError::TargetChanged)));
    }

    #[test]
    fn another_selection_seen_before_any_text_ends_the_choice() {
        let chosen = cf::Range { loc: 0, len: 3 };
        let mut anchoring = Anchoring::Pending;
        anchoring.start(Ok(focus(1, chosen)), &RecordingField::default());

        let other = anchoring.look(
            Ok(focus(1, cf::Range { loc: 4, len: 3 })),
            Post::Segment,
            soon(),
        );
        let back = anchoring.look(Ok(focus(1, chosen)), Post::Segment, soon());

        assert!(matches!(other, Err(DeliveryError::TextSelected)));
        assert!(matches!(back, Err(DeliveryError::TextSelected)));
    }

    #[test]
    fn a_selection_refuses_whatever_the_caret_tracking() {
        let selection = cf::Range { loc: 2, len: 3 };
        let hidden = Anchor {
            caret: None,
            ..anchor_with(typed_track())
        };
        let field = anchor_with(CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        });
        for anchor in [&hidden, &field] {
            let looked = anchor.look(&focus(1, selection), Post::Segment, soon());

            assert!(matches!(looked, Err(DeliveryError::TextSelected)));
        }
        for post in [Post::Segment, Post::Return] {
            let looked =
                field.look_with(&focus(1, selection), post, soon(), || Ok(false), |_| Ok(()));

            assert!(matches!(looked, Err(DeliveryError::TextSelected)));
        }
    }

    #[test]
    fn an_unreadable_field_before_any_text_lets_typing_go_on() {
        // Pid 1 exposes no field, so the read comes back unknown.
        let mut anchor = anchor_with(CaretTrack {
            expected: Some(5),
            ending: None,
            tracking: Tracking::Caret,
        });

        assert!(
            anchor
                .check(Post::Segment, caret::UnsettableSelection::Editable)
                .is_ok()
        );
        assert_eq!(anchor.caret.and_then(|track| track.expected), Some(5));
    }

    fn focus(pid: i32, selection: cf::Range) -> Focus {
        Focus {
            application: ax::UiElement::with_app_pid(pid),
            element: ax::UiElement::with_app_pid(pid),
            shown: ShownCaret::Selection(selection),
        }
    }

    fn focus_shown(shown: ShownCaret) -> Focus {
        Focus {
            shown,
            ..focus(1, caret(0))
        }
    }

    /// A focus that shows no caret, as a native document that hides its
    /// text reports.
    fn document(pid: i32) -> Focus {
        Focus {
            shown: ShownCaret::Unknown,
            ..focus(pid, caret(0))
        }
    }

    fn soon() -> Instant {
        Instant::now() + CATCH_UP_BUDGET
    }

    #[test]
    fn a_binding_during_measurement_keeps_only_the_matching_caret() {
        let rect = Rect {
            x: 10.0,
            y: 20.0,
            width: 0.0,
            height: 18.0,
        };
        for (bound, expected) in [(2, None), (1, Some(rect))] {
            let field = RecordingField::default();
            let measured = field.measure(&focus(1, caret(4)), |_| {
                Anchoring::Pending.start(Ok(focus(bound, caret(4))), &field);
                Ok(rect)
            });
            assert_eq!(measured.ok().map(|(_, rect)| rect), expected);
        }
    }

    #[test]
    fn a_web_terminals_recording_caret_is_its_bound_input() {
        let field = RecordingField::default();
        let input = |pid| Focus {
            shown: ShownCaret::Element,
            ..focus(pid, caret(0))
        };
        Anchoring::Pending.start(Ok(input(1)), &field);

        assert_eq!(field.spot(&input(1)), Some(Spot::Element));
        assert_eq!(field.spot(&input(2)), None);
    }

    #[test]
    fn recording_field_target_focus_tracks_bound_field_and_mid_dictation_selections() {
        let field = RecordingField::default();
        let initial = Focus {
            shown: ShownCaret::Selection(cf::Range { loc: 0, len: 3 }),
            ..focus(1, caret(0))
        };
        Anchoring::Pending.start(Ok(initial), &field);

        assert_eq!(
            field.target_focus(&focus(2, caret(0)), true),
            TargetFocus::Blocked
        );
        assert_eq!(
            field.target_focus(&focus(2, caret(0)), false),
            TargetFocus::Unknown
        );
        let chosen = Focus {
            shown: ShownCaret::Selection(cf::Range { loc: 0, len: 3 }),
            ..focus(1, caret(0))
        };
        assert_eq!(field.target_focus(&chosen, true), TargetFocus::Ready);
        let mid = Focus {
            shown: ShownCaret::Selection(cf::Range { loc: 2, len: 4 }),
            ..focus(1, caret(0))
        };
        assert_eq!(field.target_focus(&mid, true), TargetFocus::Blocked);
        assert_eq!(field.target_focus(&chosen, true), TargetFocus::Blocked);
        for shown in [
            ShownCaret::Highlight(0),
            ShownCaret::Unknown,
            ShownCaret::Element,
        ] {
            let same = Focus {
                shown,
                ..focus(1, caret(0))
            };
            assert_eq!(field.target_focus(&same, true), TargetFocus::Ready);
        }
    }

    #[test]
    fn the_field_that_passes_the_last_look_binds_an_unbound_press() {
        for mut anchoring in [Anchoring::Pending, Anchoring::Unavailable] {
            let looked = anchoring.look(Ok(focus(1, caret(4))), Post::Segment, soon());
            let Ok(Some(look)) = looked else {
                panic!("a text field binds the press");
            };
            assert!(!matches!(anchoring, Anchoring::Anchored(_)));

            anchoring.accept(look, &RecordingField::default()).unwrap();

            assert!(
                matches!(&anchoring, Anchoring::Anchored(Anchor { caret: Some(track), .. }) if track.expected == Some(4))
            );
        }
    }

    #[test]
    fn the_first_segment_starts_from_the_caret_its_last_look_read() {
        let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack::new(4)));

        let Ok(Some(look)) = anchoring.look(Ok(focus(1, caret(7))), Post::Segment, soon()) else {
            panic!("the bound field is looked");
        };
        anchoring.accept(look, &RecordingField::default()).unwrap();

        assert!(matches!(
            &anchoring,
            Anchoring::Anchored(Anchor { caret: Some(track), .. })
                if *track == CaretTrack::new(7)
        ));
    }

    #[test]
    fn a_return_never_binds_a_field_the_press_never_typed_into() {
        for anchoring in [Anchoring::Pending, Anchoring::Unavailable] {
            assert!(matches!(
                anchoring.look(Ok(focus(1, caret(4))), Post::Return, soon()),
                Err(DeliveryError::TargetUnverified)
            ));
        }
    }

    #[test]
    fn a_document_that_hides_its_text_binds_by_identity_alone() {
        let mut anchoring = Anchoring::Unavailable;
        let Ok(Some(look)) = anchoring.look(Ok(document(1)), Post::Segment, soon()) else {
            panic!("a document binds the press");
        };
        anchoring.accept(look, &RecordingField::default()).unwrap();

        assert!(matches!(
            anchoring.look(Ok(document(1)), Post::Return, soon()),
            Ok(None)
        ));
        assert!(matches!(
            anchoring.look(Ok(document(2)), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            anchoring.check(Post::ClosingSpace, caret::UnsettableSelection::Editable),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn an_unbound_press_tells_an_unanswered_read_from_no_text_field() {
        assert!(matches!(
            Anchoring::Pending.look(
                Err(Refusal::Unreadable("read budget spent")),
                Post::Segment,
                soon()
            ),
            Err(DeliveryError::FocusUnreadable)
        ));
    }

    #[test]
    fn no_text_field_reads_as_focus_lost_once_the_press_is_bound() {
        let unbound = Anchoring::Pending;
        let bound = Anchoring::Anchored(typed_anchor());
        let lost = || Err(Refusal::NoText("focus takes no text"));

        assert!(matches!(
            unbound.look(lost(), Post::Segment, soon()),
            Err(DeliveryError::NoTextField)
        ));
        assert!(matches!(
            bound.look(lost(), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn the_last_look_refuses_another_field_in_the_app() {
        let anchor = typed_anchor();

        assert!(matches!(
            anchor.look(&focus(2, caret(9)), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn an_unreadable_tree_leaves_submission_to_the_return_checks() {
        let anchor = Anchoring::Anchored(typed_anchor());
        assert!(anchor.check_submission(Instant::now()).is_ok());
        assert!(
            Anchoring::Unavailable
                .check_submission(Instant::now())
                .is_ok()
        );
    }

    #[test]
    fn a_selection_at_the_last_look_blocks_return_until_the_caret_is_bare() {
        let anchoring = Anchoring::Anchored(typed_anchor());
        let look = |selection| anchoring.look(Ok(focus(1, selection)), Post::Return, soon());

        assert!(matches!(
            look(cf::Range { loc: 9, len: 3 }),
            Err(DeliveryError::TextSelected)
        ));
        assert!(matches!(look(caret(9)), Ok(Some(LastLook::Caret(9)))));
    }

    #[test]
    fn a_selection_made_after_the_check_keeps_the_space_from_replacing_it() {
        let selected = cf::Range { loc: 9, len: 3 };
        assert!(matches!(
            typed_anchor().look(&focus(1, caret(9)), Post::ClosingSpace, soon()),
            Ok(Some(LastLook::Caret(9)))
        ));
        for tracking in [Tracking::Caret, Tracking::Field] {
            let anchor = anchor_with(CaretTrack {
                tracking,
                ..typed_track()
            });

            assert!(matches!(
                anchor.look(&focus(1, selected), Post::ClosingSpace, soon()),
                Err(DeliveryError::TextSelected)
            ));
        }
    }

    #[test]
    fn a_space_in_a_field_that_sets_its_caret_still_needs_the_caret() {
        // Pid 1 answers no settability, which counts as settable.
        let anchor = anchor_with(CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        });

        assert!(matches!(
            anchor.look(&focus(1, caret(2)), Post::ClosingSpace, soon()),
            Err(DeliveryError::CaretMoved)
        ));
    }

    #[test]
    fn a_space_after_the_settable_question_reads_the_selection_again() {
        // Pid 1 answers no reads, so the second selection read refuses.
        let anchor = anchor_with(CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        });

        assert!(matches!(
            anchor.look(&focus(1, caret(9)), Post::ClosingSpace, soon()),
            Err(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn a_caret_that_shows_after_binding_starts_the_tracking() {
        let mut anchoring = Anchoring::Unavailable;
        let field = RecordingField::default();
        let Ok(Some(look)) = anchoring.look(Ok(document(1)), Post::Segment, soon()) else {
            panic!("a field that hides its caret binds the press");
        };
        anchoring.accept(look, &field).unwrap();

        let Ok(Some(look)) = anchoring.look(Ok(focus(1, caret(4))), Post::Segment, soon()) else {
            panic!("the caret it shows now is looked");
        };
        anchoring.accept(look, &field).unwrap();

        assert!(matches!(
            &anchoring,
            Anchoring::Anchored(Anchor { caret: Some(track), .. })
                if *track == CaretTrack::new(4)
        ));
    }

    #[test]
    fn a_refresh_tracks_a_caret_the_bound_field_hid() {
        let mut anchor = Anchor::bind(document(1), &RecordingField::default());

        anchor.refresh(&focus(1, caret(4)));

        assert_eq!(anchor.caret, Some(CaretTrack::new(4)));
    }

    fn first_segment_at(start: cf::Index) -> CaretTrack {
        let mut track = CaretTrack::new(start);
        track.after_typing("hello");
        track
    }

    fn typed_track() -> CaretTrack {
        CaretTrack {
            expected: Some(9),
            ending: Some("hello".to_owned()),
            tracking: Tracking::Caret,
        }
    }

    pub(super) fn anchor_with(track: CaretTrack) -> Anchor {
        Anchor {
            application: ax::UiElement::with_app_pid(1),
            element: ax::UiElement::with_app_pid(1),
            watch: None,
            caret: Some(track),
            chosen: Cell::new(None),
        }
    }

    fn typed_anchor() -> Anchor {
        anchor_with(typed_track())
    }

    #[test]
    fn only_a_caret_seen_reaching_the_text_follows_it_back_to_the_start() {
        let mut track = first_segment_at(4);
        assert!(matches!(
            track.check_landed(Seen::Caret, Settled::Short(4), Post::Segment),
            Err(DeliveryError::CaretMoved)
        ));
        assert_eq!(track.moved_to(caret(4)).unwrap(), Some(4));

        for post in [Post::Segment, Post::Return] {
            let mut track = first_segment_at(4);
            assert!(matches!(
                track.check_landed(Seen::Ending, Settled::Short(4), post),
                Err(DeliveryError::TargetUnverified)
            ));
            assert_eq!(track.tracking, Tracking::Untested(4));
        }
    }

    #[test]
    fn a_landed_post_authorizes_no_selected_or_different_field() {
        assert!(matches!(
            typed_track().check_landed(Seen::Caret, Settled::Selected, Post::Segment),
            Err(DeliveryError::TextSelected)
        ));
        assert!(matches!(
            typed_track().check_landed(Seen::Ending, Settled::Left, Post::Return),
            Err(DeliveryError::TargetChanged)
        ));
    }

    #[test]
    fn an_unreadable_look_after_a_landed_post_lets_typing_go_on() {
        let mut track = typed_track();
        track
            .check_landed(Seen::Caret, Settled::Unknown("timed out"), Post::Segment)
            .unwrap();
        assert!(matches!(
            track.check_landed(
                Seen::Caret,
                Settled::Unknown("timed out"),
                Post::ClosingSpace
            ),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn an_unobserved_first_post_cannot_resume_at_its_start() {
        for post in [Post::Segment, Post::Return] {
            let mut track = first_segment_at(4);
            assert!(matches!(
                track.settle(Settled::Short(4), post),
                Err(DeliveryError::TargetUnverified)
            ));
            assert_eq!(track.tracking, Tracking::Untested(4));
        }
    }

    #[test]
    fn undo_between_a_move_and_the_follow_read_stops_typing() {
        let mut track = first_segment_at(4);
        assert!(matches!(
            track.settle(Settled::Short(6), Post::Segment),
            Err(DeliveryError::CaretMoved)
        ));
        assert!(matches!(
            track.moved_to(caret(4)),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn the_last_look_checks_for_undo_even_if_the_earlier_read_failed() {
        let mut press = Anchoring::Pending;
        let field = RecordingField::default();
        press.start(Ok(focus(1, caret(4))), &field);
        press.after_typing("hello", Observation::OnNextPost);

        for post in [Post::Segment, Post::Return, Post::ClosingSpace] {
            assert!(matches!(
                press.look(Ok(focus(1, caret(4))), post, soon()),
                Err(DeliveryError::TargetUnverified)
            ));
        }

        let look = press.look(Ok(focus(1, caret(9))), Post::Segment, soon());
        press.accept(look.unwrap().unwrap(), &field).unwrap();
        press.after_typing(" again", Observation::OnNextPost);
        assert!(matches!(
            press.look(Ok(focus(1, caret(4))), Post::Segment, soon()),
            Err(DeliveryError::CaretMoved)
        ));
    }

    #[test]
    fn a_caret_that_moved_with_the_first_segment_is_tracked() {
        let mut track = first_segment_at(4);

        let result = track.settle(Settled::After(10), Post::Segment);

        assert!(result.is_ok());
        assert_eq!(track.tracking, Tracking::Caret);
        assert_eq!(track.expected, Some(10));
    }

    #[test]
    fn a_caret_short_of_the_text_but_off_its_start_stops_the_first_check() {
        let mut track = first_segment_at(4);

        let result = track.settle(Settled::Short(6), Post::Segment);

        assert!(matches!(result, Err(DeliveryError::CaretMoved)));
    }

    #[test]
    fn a_tracked_caret_back_at_the_start_stops_typing() {
        let mut track = typed_track();

        let result = track.settle(Settled::Short(4), Post::Segment);

        assert!(matches!(result, Err(DeliveryError::CaretMoved)));
    }

    #[test]
    fn a_field_unreadable_at_first_can_still_anchor_later() {
        let mut anchoring = Anchoring::Pending;
        let field = RecordingField::default();
        let elsewhere = focus(2, caret(0));

        anchoring.start(Err(Refusal::Unreadable("too slow")), &field);
        assert!(anchoring.is_unavailable());
        anchoring.start(Err(Refusal::Unreadable("too slow")), &field);
        assert!(anchoring.is_unavailable());
        assert_eq!(field.spot(&elsewhere), Some(Spot::Offset(0)));
        anchoring.start(Ok(focus(1, caret(3))), &field);
        assert!(matches!(anchoring, Anchoring::Anchored(_)));
        assert_eq!(field.spot(&elsewhere), None);
        anchoring.start(Err(Refusal::Unreadable("too slow")), &field);
        assert!(matches!(anchoring, Anchoring::Anchored(_)));
        assert_eq!(field.spot(&elsewhere), None);
    }

    #[test]
    fn a_read_before_any_text_moves_only_the_expected_caret() {
        let mut anchor = anchor_with(CaretTrack {
            ending: None,
            ..typed_track()
        });

        anchor.refresh(&focus(1, caret(3)));
        let track = anchor.caret.as_mut().expect("a caret track");
        assert_eq!(
            (track.expected, &track.tracking),
            (Some(3), &Tracking::Untested(3))
        );

        track.ending = Some("hello".to_owned());
        anchor.refresh(&focus(1, caret(7)));
        assert_eq!(anchor.caret.and_then(|track| track.expected), Some(3));
    }

    #[test]
    fn after_marked_text_words_go_where_the_caret_is_but_a_return_needs_it_after_them() {
        // The caret still shows where the marked text began.
        let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack::new(4)));
        let look = |anchoring: &Anchoring, at, post| {
            anchoring.look(Ok(focus(1, caret(at))), post, Instant::now())
        };
        anchoring.after_composing("hello");
        anchoring.after_typing("hello", Observation::Background(FocusLoss::Recheck));

        assert!(matches!(
            look(&anchoring, 4, Post::Segment),
            Ok(Some(LastLook::Caret(4)))
        ));
        for elsewhere in [4, 30] {
            assert!(matches!(
                look(&anchoring, elsewhere, Post::Return),
                Err(DeliveryError::TargetUnverified)
            ));
        }
        assert!(look(&anchoring, 9, Post::Return).is_ok());

        anchoring.after_composing(" ");
        anchoring.after_closing_space(" ");
        assert!(look(&anchoring, 10, Post::Return).is_ok());

        anchoring.caret_follows_composition();
        assert!(look(&anchoring, 4, Post::Return).is_ok());
    }

    #[test]
    fn a_moved_bare_caret_is_followed() {
        assert_eq!(typed_track().moved_to(caret(3)).ok(), Some(Some(3)));
    }

    #[test]
    fn nothing_moves_with_the_caret_back_after_the_text_or_one_that_stays_put() {
        assert_eq!(typed_track().moved_to(caret(9)).ok(), Some(None));
        let field = CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        };
        assert_eq!(field.moved_to(caret(3)).ok(), Some(None));
    }

    #[test]
    fn a_followed_caret_keeps_what_the_field_showed_of_its_caret() {
        let cases = [
            (Tracking::Caret, Tracking::Caret),
            (Tracking::Untested(4), Tracking::Untested(2)),
            (Tracking::FixedCaret(4), Tracking::Caret),
        ];
        for (tracking, restarted) in cases {
            let mut track = CaretTrack {
                tracking,
                ..typed_track()
            };

            track.restart(2, "ab".to_owned());

            assert_eq!(
                track,
                CaretTrack {
                    expected: Some(2),
                    ending: Some("ab".to_owned()),
                    tracking: restarted,
                }
            );
        }
    }

    #[test]
    fn following_refuses_a_selection_before_reading_the_field() {
        let mut anchoring = Anchoring::Anchored(typed_anchor());

        let followed = anchoring.follow_caret(Ok(focus(1, cf::Range { loc: 3, len: 2 })));

        assert!(matches!(followed, Err(DeliveryError::TextSelected)));
    }

    #[test]
    fn a_press_bound_to_nothing_has_nothing_to_follow() {
        for mut anchoring in [Anchoring::Pending, Anchoring::Unavailable] {
            assert_eq!(
                anchoring.follow_caret(Ok(focus(1, caret(3)))).ok(),
                Some(false)
            );
        }
    }

    #[test]
    fn another_field_taking_focus_is_told_apart_from_a_moved_caret() {
        let mut track = typed_track();

        assert!(matches!(
            track.settle(Settled::Left, Post::Segment),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            track.settle(Settled::Moved("caret moved"), Post::Segment),
            Err(DeliveryError::CaretMoved)
        ));
    }

    #[test]
    fn typed_text_advances_by_utf16_units() {
        assert_eq!(advanced(3, " hello"), 9);
        assert_eq!(advanced(0, "🙂"), 2);
        assert_eq!(advanced(0, "سلام"), 4);
    }

    #[test]
    fn the_ending_keeps_the_last_units_as_a_split_read_would() {
        assert_eq!(ending_of("hello"), "hello");
        let long = format!("{}🙂", "a".repeat(ENDING_UNITS - 1));
        assert_eq!(
            ending_of(&long),
            format!("{}🙂", "a".repeat(ENDING_UNITS - 2))
        );
        let split = format!("🙂{}", "a".repeat(ENDING_UNITS - 1));
        assert_eq!(ending_of(&split), "a".repeat(ENDING_UNITS - 1));
    }

    #[test]
    fn a_caret_that_catches_up_continues() {
        let mut reads = [
            Settled::Short(4),
            Settled::Unknown("no selection"),
            Settled::After(9),
        ]
        .into_iter();
        let deadline = Instant::now() + Duration::from_secs(1);

        let result = wait_for_caret(deadline, || {
            reads.next().expect("must stop at the caught-up caret")
        });

        assert_eq!(result, Settled::After(9));
        assert!(reads.next().is_none());
    }

    #[test]
    fn only_a_selection_that_cannot_be_set_allows_an_unmoving_caret() {
        for post in [Post::Segment, Post::Return] {
            let mut track = first_segment_at(4);
            let mut first = true;
            let settled = poll_caret(
                soon(),
                None,
                |_| Some(false),
                |known_unsettable, _| {
                    assert!(known_unsettable);
                    assert!(std::mem::take(&mut first));
                    Settled::Short(4)
                },
            );
            track.settle(settled, post).unwrap();
            assert_eq!(track.tracking, Tracking::Field);
        }

        for settable in [Some(true), None] {
            let mut reads = [Settled::Short(4), Settled::After(9)].into_iter();
            let settled = poll_caret(
                soon(),
                None,
                |_| settable,
                |known_unsettable, _| {
                    assert!(!known_unsettable);
                    reads.next().unwrap()
                },
            );
            assert_eq!(settled, Settled::After(9));
        }
    }

    #[test]
    fn an_expired_watch_gets_one_live_read_without_restarting_the_wait() {
        let expired = Instant::now() - CATCH_UP_BUDGET;
        let remaining = Instant::now() + POLL_INTERVAL;
        let mut reads = 0;
        let settled = poll_caret(
            remaining,
            Some(expired),
            |_| panic!("the watch budget is spent"),
            |known_unsettable, deadline| {
                assert!(!known_unsettable);
                reads += 1;
                assert_eq!(reads, 1);
                assert_eq!(deadline, remaining);
                Settled::Short(4)
            },
        );
        assert_eq!(reads, 1);
        assert!(matches!(
            first_segment_at(4).settle(settled, Post::Return),
            Err(DeliveryError::TargetUnverified)
        ));
    }

    #[test]
    fn a_spent_check_budget_never_waits_for_a_later_watch_deadline() {
        let spent = Instant::now();
        let mut reads = 0;
        let settled = poll_caret(
            spent,
            Some(spent + CATCH_UP_BUDGET),
            |_| panic!("the check budget is spent"),
            |known_unsettable, deadline| {
                assert!(!known_unsettable);
                reads += 1;
                assert_eq!(reads, 1);
                assert_eq!(deadline, spent);
                Settled::Unknown("read budget spent")
            },
        );
        assert_eq!(settled, Settled::Unknown("read budget spent"));
    }

    #[test]
    fn a_clear_move_stops_typing_without_waiting() {
        let mut reads = [Settled::Moved("caret moved")].into_iter();
        let deadline = Instant::now() + Duration::from_secs(60);

        let result = wait_for_caret(deadline, || {
            reads.next().expect("must stop at the first clear move")
        });

        assert_eq!(result, Settled::Moved("caret moved"));
    }

    #[test]
    fn a_caret_that_never_catches_up_settles_short() {
        let deadline = Instant::now() + Duration::from_millis(20);

        let result = wait_for_caret(deadline, || Settled::Short(4));

        assert_eq!(result, Settled::Short(4));
    }

    #[test]
    fn a_read_cut_off_by_the_deadline_keeps_the_short_caret() {
        let mut first = true;
        let deadline = Instant::now() + Duration::from_millis(20);

        let result = wait_for_caret(deadline, || {
            if std::mem::take(&mut first) {
                Settled::Short(4)
            } else {
                Settled::Unknown("read budget spent")
            }
        });

        assert_eq!(result, Settled::Short(4));
    }

    #[test]
    fn an_unreadable_field_proves_nothing() {
        let deadline = Instant::now() + Duration::from_millis(20);

        let result = wait_for_caret(deadline, || Settled::Unknown("no selection"));

        assert_eq!(result, Settled::Unknown("no selection"));
    }
}
