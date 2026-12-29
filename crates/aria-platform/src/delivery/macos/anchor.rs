//! Without a reliable caret offset, streamed typing checks the field's identity.
//! A terminal pin does not establish what is selected in its window.
//!
//! The caller can follow a moved caret if nothing is selected. Only the first
//! segment can replace a writable selection present since the press began.
//!
//! Smart quotes change characters but not length, so the caret's offset
//! decides first. If an app changed the length, the last typed characters
//! before the caret decide instead. They are never logged.
//!
//! Undo can put the caret back where typing began before Aria sees it move.
//! Only a field whose selection Accessibility cannot set, such as a terminal,
//! one that just took marked text, or one that keeps reading as empty,
//! can keep typing at that offset without proof the caret moved.
//!
//! Return needs a bare caret after the typed text, or at its start if nothing
//! was typed. A closing space needs one after the text, unless it extends
//! active marked text. Where the caret is ignored, focus is enough for both,
//! but an automatic Return is refused.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cidre::{arc, ax, cf};

use super::caret::{self, Focus, Refusal, ShownCaret};
use super::element::{self, PopupFocus};
use super::placement;
use crate::delivery::{DeliveryError, Rect, ReturnSupport, TargetFocus};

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
    selection: Arc<SelectionHistory>,
}

#[derive(Default)]
struct SelectionHistory {
    initial: OnceLock<Initial>,
    blocked: AtomicBool,
}

impl SelectionHistory {
    fn revoke(&self) {
        if let Some(initial) = self.initial.get() {
            initial.active.store(false, Ordering::Release);
        }
    }

    fn observe(&self, focus: &Focus) -> bool {
        if let Some(initial) = self.initial.get() {
            initial.observe(focus.selection());
        }
        // An identity-only field can hide a selection it already showed.
        if focus.shown == ShownCaret::Unknown {
            return self.blocked.load(Ordering::Acquire);
        }
        let blocked = focus.needs_clear_selection();
        self.blocked.store(blocked, Ordering::Release);
        blocked
    }

    fn initial_active(&self) -> bool {
        self.initial
            .get()
            .is_some_and(|initial| initial.active.load(Ordering::Acquire))
    }
}

// Either the recording observer or the posting thread can invalidate the
// press's first range. Seeing that same range again never restores it.
struct Initial {
    range: cf::Range,
    active: AtomicBool,
}

impl Initial {
    fn observe(&self, selection: Option<cf::Range>) {
        if selection != Some(self.range) {
            self.active.store(false, Ordering::Release);
        }
    }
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
    pub(super) fn revoke_initial(&self) {
        self.selection.revoke();
    }

    pub(super) fn look(
        &self,
        process: u32,
        surface: super::Surface,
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
        let focus = match caret::read_focus_on(surface, process, PopupFocus::Suggestion, deadline)
            .and_then(|focus| surface.check(focus))
        {
            Ok(focus) => focus,
            Err(refusal @ (Refusal::NoText(_) | Refusal::Changed(_))) => {
                // A Return would act on whatever has focus, such as a suggestion.
                let target_focus = if in_front() {
                    self.revoke_unless_popup(process, surface);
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
        let mut confirmed = Ok(());
        let position = self.measure(&focus, |spot| {
            let rect = match spot {
                Spot::Offset(offset) => placement::caret(&focus.element, offset, deadline),
                Spot::Element => placement::element_caret(&focus.element, deadline),
            }
            .ok_or(UNMEASURED)?;
            if let Err(refusal) = focus.check_focus(deadline) {
                confirmed = Err(refusal);
                return Err(refusal);
            }
            if !in_front() {
                return Err(BEHIND);
            }
            Ok(rect)
        });
        let target_focus = match confirmed {
            Ok(()) => self.target_focus(&focus, in_front()),
            Err(Refusal::Changed(_) | Refusal::NoText(_)) if in_front() => {
                self.revoke_unless_popup(process, surface);
                TargetFocus::Blocked
            }
            Err(_) => TargetFocus::Unknown,
        };
        FieldLook {
            position,
            focus: target_focus,
        }
    }

    /// The press keeps its starting place while its own field shows a popup, or
    /// while nothing shows that the person left.
    fn revoke_unless_popup(&self, process: u32, surface: super::Surface) {
        let deadline = Instant::now() + placement::READ_BUDGET;
        let focus = caret::read_focus_on(surface, process, PopupFocus::Field, deadline);
        if self.left_field(focus.as_ref()) {
            self.selection.revoke();
        }
    }

    fn left_field(&self, focus: Result<&Focus, &Refusal>) -> bool {
        match (focus, self.element.get()) {
            (Err(Refusal::Unreadable(_)), _) => false,
            (Err(Refusal::NoText(_) | Refusal::Changed(_)), _) => true,
            (Ok(focus), None) => !focus.popup_open,
            (Ok(focus), Some(field)) => field
                .try_lock()
                .is_ok_and(|bound| !bound.equal(&focus.element)),
        }
    }

    fn target_focus(&self, focus: &Focus, in_front: bool) -> TargetFocus {
        if !in_front {
            return TargetFocus::Unknown;
        }
        let blocked = if let Some(field) = self.element.get() {
            let Ok(bound) = field.try_lock() else {
                return TargetFocus::Unknown;
            };
            if !bound.equal(&focus.element) {
                self.selection.revoke();
                return TargetFocus::Blocked;
            }
            self.selection.observe(focus) && !self.selection.initial_active()
        } else {
            focus.needs_clear_selection()
        };
        if blocked {
            TargetFocus::Blocked
        } else {
            TargetFocus::Ready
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
            ShownCaret::Selection(_)
            | ShownCaret::Blocked
            | ShownCaret::Ignored
            | ShownCaret::Unknown => None,
        }
    }
}

pub(super) enum Anchoring {
    Pending,
    /// Nothing is bound yet, and the first read came while the target was
    /// away from the front. A selection a later read sees may be one made
    /// since, so none is the person's choice.
    Away,
    Anchored(Anchor),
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
                if let Some(range) = focus.selection() {
                    field.selection.initial.get_or_init(|| Initial {
                        range,
                        active: AtomicBool::new(true),
                    });
                }
                *self = Self::Anchored(Anchor::bind(focus, field));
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
            (Self::Anchored(anchor), Err(Refusal::NoText(_) | Refusal::Changed(_))) => {
                anchor.selection.revoke();
            }
            (Self::Anchored(_), Err(Refusal::Unreadable(_))) | (Self::Unavailable, Err(_)) => {}
        }
    }

    pub(super) fn spend_first_read(&mut self) {
        match self {
            Self::Pending => *self = Self::Away,
            Self::Anchored(anchor) => anchor.selection.revoke(),
            Self::Away | Self::Unavailable => {}
        }
    }

    pub(super) fn is_bound(&self) -> bool {
        matches!(self, Self::Anchored(_))
    }

    pub(super) fn return_support(&self, terminal: bool) -> ReturnSupport {
        let Self::Anchored(anchor) = self else {
            return ReturnSupport::Unavailable;
        };
        if anchor.ignores_caret {
            return ReturnSupport::InterceptOnly;
        }
        match anchor.caret.as_ref().map(|track| &track.tracking) {
            None | Some(Tracking::Field) => ReturnSupport::Unavailable,
            Some(tracking) if terminal && *tracking != Tracking::Caret => ReturnSupport::OfferOnly,
            Some(_) => ReturnSupport::OfferAndIntercept,
        }
    }

    pub(super) fn ignores_caret(&self) -> bool {
        matches!(self, Self::Anchored(anchor) if anchor.ignores_caret)
    }

    pub(super) fn can_replay(&self) -> bool {
        self.ignores_caret() || matches!(self, Self::Anchored(anchor) if anchor.is_at_start())
    }

    pub(super) fn check(&mut self, post: Post) -> Result<(), DeliveryError> {
        match self {
            Self::Anchored(anchor) => anchor.check(post),
            Self::Pending | Self::Away | Self::Unavailable if post == Post::Segment => {
                *self = Self::Unavailable;
                Ok(())
            }
            // Nothing is bound to check yet, so `look` decides.
            Self::Pending | Self::Away | Self::Unavailable if post == Post::Replay => Ok(()),
            Self::Pending | Self::Away | Self::Unavailable => Err(DeliveryError::TargetUnverified),
        }
    }

    /// The element and its caret offset, while the caret rests where the
    /// next segment types.
    pub(super) fn resting_caret(
        &self,
        surface: super::Surface,
        process: u32,
        deadline: Instant,
    ) -> Option<(arc::R<ax::UiElement>, cf::Index)> {
        match self {
            Self::Anchored(anchor) => anchor.resting_caret(deadline),
            Self::Pending | Self::Away => {
                let focus =
                    caret::read_focus_on(surface, process, PopupFocus::Suggestion, deadline)
                        .ok()?;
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
            anchor.selection.revoke();
            anchor.watch = None;
            if let Some(track) = &mut anchor.caret {
                track.after_composing(text);
            }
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
    /// answered only now still keeps later text. Its Return refuses, unless the
    /// caret is ignored.
    pub(super) fn look(
        &self,
        focus: Result<Focus, Refusal>,
        post: Post,
        deadline: Instant,
    ) -> Result<Option<LastLook>, DeliveryError> {
        match (self, focus) {
            (Self::Anchored(anchor), Ok(focus)) => anchor.look(&focus, post, deadline),
            (Self::Anchored(anchor), Err(refusal)) => Err(anchor.refuse(refusal)),
            (Self::Pending | Self::Away | Self::Unavailable, Ok(focus))
                if post == Post::Replay && focus.shown == ShownCaret::Ignored =>
            {
                Ok(None)
            }
            // A Return must not choose the field it lands in.
            (Self::Pending | Self::Away | Self::Unavailable, _) if post != Post::Segment => {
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
            (Self::Anchored(anchor), LastLook::Initial) => {
                let initial = anchor
                    .selection
                    .initial
                    .get()
                    .ok_or(DeliveryError::TargetUnverified)?;
                if initial.range.len == 0 {
                    if !initial.active.swap(false, Ordering::AcqRel) {
                        return Err(DeliveryError::TargetUnverified);
                    }
                } else {
                    // A refused composition can run the guard again before
                    // any keys post. Only typing spends the replacement.
                    if !initial.active.load(Ordering::Acquire) {
                        return Err(text_selected());
                    }
                    let track = anchor
                        .caret
                        .as_mut()
                        .ok_or(DeliveryError::TargetUnverified)?;
                    track.tracking = Tracking::Replacing(initial.range);
                }
            }
            (Self::Pending | Self::Away | Self::Unavailable, LastLook::Bind(focus)) => {
                let selected = focus.needs_clear_selection();
                *self = Self::Anchored(Anchor::bind(focus, field));
                if selected {
                    return Err(text_selected());
                }
            }
            (Self::Anchored(_), LastLook::Bind(_))
            | (
                Self::Pending | Self::Away | Self::Unavailable,
                LastLook::Caret(_) | LastLook::Initial,
            ) => {
                return Err(DeliveryError::TargetUnverified);
            }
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
            (Self::Anchored(anchor), Err(refusal)) => Err(anchor.refuse(refusal)),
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
    Initial,
    /// The element an unbound press types into.
    Bind(Focus),
    /// Where the bound element's caret sits, which an app's correction of
    /// earlier text may have moved.
    Caret(cf::Index),
}

pub(super) struct Anchor {
    ignores_caret: bool,
    application: arc::R<ax::UiElement>,
    element: arc::R<ax::UiElement>,
    watch: Option<Watch>,
    caret: Option<CaretTrack>,
    selection: Arc<SelectionHistory>,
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
    /// A Return that needs the caret right after the typed text.
    Return,
    /// A Return the person asked for, where the caret still rests at its start
    /// or is ignored.
    Replay,
}

impl Post {
    fn continues(self) -> bool {
        matches!(self, Self::Segment | Self::Return)
    }

    pub(super) fn is_return(self) -> bool {
        matches!(self, Self::Return | Self::Replay)
    }

    /// A Return would choose the popup's suggestion.
    pub(super) fn popup_focus(self) -> PopupFocus {
        if self.is_return() {
            PopupFocus::Suggestion
        } else {
            PopupFocus::Field
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CaretTrack {
    expected: cf::Index,
    /// The end of the text typed last. `None` before the first segment.
    ending: Option<String>,
    tracking: Tracking,
}

#[derive(Debug, PartialEq, Eq)]
enum Tracking {
    /// Holds the caret's offset before the first segment, until a check
    /// judges it.
    Untested(cf::Index),
    Replacing(cf::Range),
    /// The caret moves with typed text, so it shows where typing goes.
    Caret,
    /// A bare caret that does not move cannot confirm delivery for Return.
    Field,
    /// VS Code's Accessibility caret can stay put as marked text lands. The
    /// next segment starts from the caret it finds then. A Return still needs
    /// the caret after the words.
    Composed(cf::Range),
}

impl CaretTrack {
    fn is_composed(&self) -> bool {
        matches!(self.tracking, Tracking::Composed(_))
    }

    fn shown_by(focus: &Focus) -> Option<Self> {
        Some(Self::new(focus.selection()?.loc))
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
        }
        self.settle(settled, insertion)
    }

    fn verdict_with(
        &self,
        ending: &str,
        selection: cf::Range,
        insertion: Post,
        text_before: impl FnOnce() -> Option<String>,
    ) -> Verdict {
        let at_expected = self.expected == selection.loc;
        // The same ending may already sit before the first post.
        if selection.len == 0 && self.is_unconfirmed_start(selection.loc) {
            return Verdict::Behind(selection.loc);
        }
        let before =
            if insertion.continues() && !self.is_composed() && selection.len == 0 && !at_expected {
                text_before()
            } else {
                None
            };
        judge(
            self.expected,
            ending,
            selection,
            insertion,
            before.as_deref(),
        )
    }

    fn new(caret: cf::Index) -> Self {
        Self {
            expected: caret,
            ending: None,
            tracking: Tracking::Untested(caret),
        }
    }

    fn landed(&mut self, caret: cf::Index) {
        self.expected = caret;
        if matches!(
            self.tracking,
            Tracking::Untested(_) | Tracking::Replacing(_)
        ) {
            self.tracking = Tracking::Caret;
        }
    }

    fn is_unconfirmed_start(&self, caret: cf::Index) -> bool {
        self.expected != caret
            && match self.tracking {
                Tracking::Untested(start) => start == caret,
                Tracking::Replacing(range) => range.loc == caret,
                _ => false,
            }
    }

    fn short_error(&self, caret: cf::Index) -> DeliveryError {
        if self.is_unconfirmed_start(caret) {
            tracing::info!("caret still where typing started; the post is refused");
            // The caller follows CaretMoved, which could submit a draft after Undo.
            return DeliveryError::TargetUnverified;
        }
        self.moved_error("caret short of the typed text")
    }

    fn ending_before(&self, insertion: Post) -> Option<&str> {
        let goes_anywhere = insertion == Post::Segment && self.is_composed();
        self.ending.as_deref().filter(|_| !goes_anywhere)
    }

    fn moved_error(&self, reason: &'static str) -> DeliveryError {
        if self.is_composed() {
            // The caller follows CaretMoved, which could submit an older draft.
            return DeliveryError::TargetUnverified;
        }
        caret_moved(reason)
    }

    fn settle(&mut self, settled: Settled, insertion: Post) -> Result<(), DeliveryError> {
        match settled {
            Settled::After(caret) => self.landed(caret),
            Settled::Unsettable(caret)
                if insertion == Post::Segment && self.is_unconfirmed_start(caret) =>
            {
                tracing::info!("caret stays put as text lands; only the field is checked");
                self.tracking = Tracking::Field;
            }
            Settled::Short(caret) | Settled::Unsettable(caret) => {
                return Err(self.short_error(caret));
            }
            Settled::Moved(reason) => return Err(self.moved_error(reason)),
            Settled::Selected | Settled::Replacing => return Err(text_selected()),
            Settled::Left => return Err(target_changed("another element took focus")),
            Settled::Unknown(reason) if insertion != Post::Segment => {
                tracing::info!(reason, "insertion point unreadable; the post is refused");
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
        if self.expected == selection.loc || self.tracking == Tracking::Field {
            return Ok(None);
        }
        if self.is_unconfirmed_start(selection.loc) {
            return Err(DeliveryError::TargetUnverified);
        }
        Ok(Some(selection.loc))
    }

    fn restart(&mut self, caret: cf::Index, ending: String) {
        self.expected = caret;
        self.ending = Some(ending);
        if matches!(
            self.tracking,
            Tracking::Untested(_) | Tracking::Replacing(_)
        ) {
            self.tracking = Tracking::Untested(caret);
        }
    }

    /// Ends on this segment's text alone once it is long enough to mark a
    /// place, since an app may fix earlier text, as `dont` → `don't`. Short
    /// paced posts extend the previous ending instead. Returns what a watch
    /// needs to see it land, unless only the field is checked.
    fn after_typing(&mut self, text: &str) -> Option<(cf::Index, &str, FirstCheck)> {
        self.expected = advanced(self.expected, text);
        let next = if text.encode_utf16().count() < MIN_ENDING_UNITS {
            ending_after(self.ending.as_deref(), text)
        } else {
            ending_of(text)
        };
        let first_check = self.first_check();
        let ending = self.ending.insert(next);
        Some((self.expected, ending, first_check?))
    }

    fn first_check(&self) -> Option<FirstCheck> {
        match self.tracking {
            Tracking::Untested(_) => Some(FirstCheck::EndsUnsettable),
            Tracking::Replacing(range) => Some(FirstCheck::Replacing(range)),
            Tracking::Caret => Some(FirstCheck::KeepsPolling),
            Tracking::Field | Tracking::Composed(_) => None,
        }
    }

    fn after_composing(&mut self, text: &str) {
        let original = match self.tracking {
            Tracking::Composed(range) | Tracking::Replacing(range) => range,
            _ => cf::Range {
                loc: self.expected,
                len: 0,
            },
        };
        self.expected = advanced(self.expected, text);
        self.ending = Some(ending_after(self.ending.as_deref(), text));
        self.tracking = Tracking::Composed(original);
    }

    fn replacing(&self, selection: cf::Range, post: Post) -> bool {
        match self.tracking {
            Tracking::Replacing(range) => selection == range,
            Tracking::Composed(range) if post == Post::Return && selection.len > 0 => {
                // The field may still show the original selection or the marked range.
                selection == range
                    || (selection.loc == range.loc && selection.len == self.expected - range.loc)
            }
            _ => false,
        }
    }

    /// A lone space would match any caret after a space, so it extends the
    /// segment's ending.
    fn after_closing_space(&mut self, space: &str) -> Option<(cf::Index, FirstCheck)> {
        self.expected = advanced(self.expected, space);
        self.ending = Some(ending_after(self.ending.as_deref(), space));
        Some((self.expected, self.first_check()?))
    }
}

impl Anchor {
    fn refuse(&self, refusal: Refusal) -> DeliveryError {
        if !matches!(refusal, Refusal::Unreadable(_)) {
            self.selection.revoke();
        }
        match refusal {
            Refusal::NoText(reason) => target_changed(reason),
            Refusal::Changed(_) | Refusal::Unreadable(_) => DeliveryError::FocusUnreadable,
        }
    }

    fn bind(focus: Focus, field: &RecordingField) -> Self {
        field
            .element
            .get_or_init(|| Mutex::new(focus.element.clone()));
        let caret = CaretTrack::shown_by(&focus);
        field.selection.observe(&focus);
        Self {
            ignores_caret: focus.shown == ShownCaret::Ignored,
            application: focus.application,
            element: focus.element,
            watch: None,
            caret,
            selection: Arc::clone(&field.selection),
        }
    }

    /// The user may have typed or clicked between the press and its first
    /// segment, so the caret is read again then.
    fn refresh(&mut self, focus: &Focus) {
        if self.is_at_start() {
            self.selection.revoke();
        }
        if !self.element.equal(&focus.element) {
            self.selection.revoke();
            return;
        }
        self.selection.observe(focus);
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
            Some(track) if track.ending.is_some() && !track.is_composed() => {
                track.landed(caret);
            }
            Some(_) | None => self.caret = Some(CaretTrack::new(caret)),
        }
    }

    fn after_typing(&mut self, text: &str, observation: Observation) {
        self.selection.revoke();
        let Some(track) = self.caret.as_mut().filter(|track| !track.is_composed()) else {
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
        self.selection.revoke();
        let Some(track) = self.caret.as_mut().filter(|track| !track.is_composed()) else {
            return;
        };
        let Some((expected, first_check)) = track.after_closing_space(space) else {
            return;
        };
        if let Some(watch) = &mut self.watch {
            watch.start(expected, space, first_check);
        }
    }

    fn check(&mut self, insertion: Post) -> Result<(), DeliveryError> {
        // Waiting on the watch and checking the caret share one budget.
        // The route still checks the target immediately before posting.
        let deadline = Instant::now() + CATCH_UP_BUDGET;
        let result = self.check_position(insertion, deadline, |anchor, end| {
            anchor
                .read_position(insertion.popup_focus(), end)
                .map(|(_, selection)| selection)
        });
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
        deadline: Instant,
        mut read: impl FnMut(&Self, Instant) -> Result<cf::Range, Settled>,
    ) -> Result<(), DeliveryError> {
        if self.needs_only_focus(insertion) {
            return self.check_element(insertion, deadline);
        }
        if insertion == Post::Replay {
            return self
                .is_at_start()
                .then_some(())
                .ok_or(DeliveryError::TargetUnverified);
        }
        let tracked = self
            .caret
            .as_ref()
            .and_then(|track| Some((track, track.ending_before(insertion)?)));
        let Some((track, ending)) = tracked else {
            if insertion != Post::Segment {
                return Err(DeliveryError::TargetUnverified);
            }
            return self.check_element(insertion, deadline);
        };
        if track.tracking == Tracking::Field && insertion != Post::Segment {
            return Err(DeliveryError::TargetUnverified);
        }
        let evidence = self.watch.as_mut().map(Watch::finish);
        let started = Instant::now();
        let mut observe = |anchor: &Self, track: &CaretTrack, ending: &str, deadline| {
            let selection = match read(anchor, deadline) {
                Ok(selection) => selection,
                Err(settled) => return settled,
            };
            if track.replacing(selection, insertion) {
                return Settled::Replacing;
            }
            Settled::from(anchor.verdict(track, ending, selection, insertion, deadline))
        };
        let settled = match evidence {
            Some((Evidence::FocusLost, _)) => {
                return Err(target_changed("focus left during automatic submission"));
            }
            Some((Evidence::Landed(seen), _)) => {
                return self.check_landed_with(seen, insertion, |anchor, track, ending| {
                    observe(anchor, track, ending, deadline)
                });
            }
            Some((Evidence::Unsettable, _)) => {
                observe(self, track, ending, deadline).into_unsettable()
            }
            Some((Evidence::StillEmpty, _)) if insertion == Post::Segment => {
                tracing::info!("field still reads as empty after text; only focus is checked");
                self.caret.as_mut().expect("checked caret").tracking = Tracking::Field;
                return self.check_element(insertion, deadline);
            }
            None if track.tracking == Tracking::Field => {
                return self.check_element(insertion, deadline);
            }
            Some((Evidence::Unconfirmed | Evidence::StillEmpty, _)) | None => {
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
                    |deadline| observe(self, track, ending, deadline),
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
        if !self.element.equal(&focus.element) {
            self.selection.revoke();
            return Err(target_changed("another element took focus"));
        }
        if self.selection.observe(focus) {
            if insertion == Post::Segment && self.selection.initial_active() {
                return Ok(Some(LastLook::Initial));
            }
            return Err(text_selected());
        }
        if self.needs_only_focus(insertion) {
            return Ok(None);
        }
        if insertion == Post::Replay {
            return self
                .is_at_start()
                .then_some(Some(LastLook::Initial))
                .ok_or(DeliveryError::TargetUnverified);
        }
        let Some(track) = &self.caret else {
            if insertion != Post::Segment {
                return Err(DeliveryError::TargetUnverified);
            }
            return Ok(focus
                .selection()
                .map(|selection| LastLook::Caret(selection.loc)));
        };
        let selection = focus
            .selection()
            .ok_or_else(|| target_changed("the field stopped showing its caret"))?;
        let Some(ending) = track.ending_before(insertion) else {
            if insertion != Post::Segment {
                return Err(DeliveryError::TargetUnverified);
            }
            return Ok(Some(LastLook::Caret(selection.loc)));
        };
        if track.tracking == Tracking::Field {
            return (insertion == Post::Segment)
                .then_some(None)
                .ok_or(DeliveryError::TargetUnverified);
        }
        match self.verdict(track, ending, selection, insertion, deadline) {
            Verdict::Continues(_) if track.is_composed() && insertion == Post::Return => Ok(None),
            Verdict::Continues(caret) => {
                // Reading the typed ending gives the user time to move the caret.
                if track.expected != caret {
                    self.confirm(selection, insertion.popup_focus(), deadline)?;
                }
                Ok(Some(LastLook::Caret(caret)))
            }
            Verdict::Behind(caret) => Err(track.short_error(caret)),
            Verdict::Moved(reason) => Err(track.moved_error(reason)),
            Verdict::Selected => Err(text_selected()),
        }
    }

    fn needs_only_focus(&self, post: Post) -> bool {
        self.ignores_caret && matches!(post, Post::ClosingSpace | Post::Replay)
    }

    fn is_at_start(&self) -> bool {
        self.selection
            .initial
            .get()
            .is_some_and(|initial| initial.range.len == 0 && initial.active.load(Ordering::Acquire))
    }

    // A failed read leaves the initial selection intact. Even a change
    // seen only by the recording observer revokes permission to replace it.
    fn observed_selection(
        &self,
        read: Result<element::Selection, &'static str>,
    ) -> Result<cf::Range, Settled> {
        let selection = match read.map_err(Settled::Unknown)? {
            element::Selection::Single(selection) => Ok(selection),
            element::Selection::Multiple => Err(Settled::Selected),
            element::Selection::Absent => Err(Settled::Unknown("no selection")),
        };
        if let Some(initial) = self.selection.initial.get() {
            initial.observe(selection.ok());
        }
        selection
    }

    /// A field keeps answering reads after focus or its selection moves on.
    /// So the selection is read again, then focus, and neither may have
    /// changed.
    fn confirm(
        &self,
        selection: cf::Range,
        popup: PopupFocus,
        deadline: Instant,
    ) -> Result<(), DeliveryError> {
        match element::confirm_selection(&self.element, selection, deadline) {
            Ok(element::Confirmation::Same) => {}
            Ok(element::Confirmation::Blocked | element::Confirmation::Conflicting) => {
                return Err(text_selected());
            }
            Ok(element::Confirmation::Moved) | Err(_) => {
                return Err(DeliveryError::FocusUnreadable);
            }
        }
        match self.holds_focus(popup, deadline) {
            Ok(true) => Ok(()),
            Ok(false) => Err(target_changed("another element took focus")),
            Err(reason) => Err(target_changed(reason)),
        }
    }

    fn follow_caret(&mut self, focus: &Focus) -> Result<bool, DeliveryError> {
        if !self.element.equal(&focus.element) {
            self.selection.revoke();
            return Err(target_changed("another element took focus"));
        }
        if self.selection.observe(focus) {
            return Err(text_selected());
        }
        let Some(track) = &self.caret else {
            return Ok(false);
        };
        let selection = focus
            .selection()
            .ok_or_else(|| target_changed("the field stopped showing its caret"))?;
        let Some(caret) = track.moved_to(selection)? else {
            return Ok(false);
        };
        let deadline = Instant::now() + CATCH_UP_BUDGET;
        let units = caret.min(cf::Index::try_from(ENDING_UNITS).unwrap_or(cf::Index::MAX));
        let ending = self
            .text_before(caret, units, deadline)
            .ok_or_else(|| caret_moved("the text before the caret is unreadable"))?;
        // A caret still moving may be an app applying the last segment.
        self.confirm(selection, PopupFocus::Field, deadline)?;
        if let Some(track) = &mut self.caret {
            track.restart(caret, ending);
        }
        Ok(true)
    }

    fn resting_caret(&self, deadline: Instant) -> Option<(arc::R<ax::UiElement>, cf::Index)> {
        let track = self.caret.as_ref()?;
        // A selection, inline completions included, hides the ghost so it
        // never covers highlighted text.
        let (focused, selection) = self.read_position(PopupFocus::Field, deadline).ok()?;
        if selection.len != 0 || focused.popup_open {
            return None;
        }
        if track.expected == selection.loc {
            return Some((focused.element, selection.loc));
        }
        // If the app changed the typed text's length, its ending still marks
        // where typing continues.
        let ending = track.ending.as_deref()?;
        let before = self.text_before(selection.loc, units_of(ending), deadline);
        marks_place(ending, before.as_deref()).then_some((focused.element, selection.loc))
    }

    fn read_position(
        &self,
        popup: PopupFocus,
        deadline: Instant,
    ) -> Result<(element::Focused, cf::Range), Settled> {
        let focused =
            element::focus_in(&self.application, popup, deadline).map_err(Settled::Unknown)?;
        let Some(focused) = focused.filter(|focused| self.element.equal(&focused.element)) else {
            self.selection.revoke();
            return Err(Settled::Left);
        };
        let selection =
            self.observed_selection(element::shown_selection(&self.element, deadline))?;
        Ok((focused, selection))
    }

    fn verdict(
        &self,
        track: &CaretTrack,
        ending: &str,
        selection: cf::Range,
        insertion: Post,
        deadline: Instant,
    ) -> Verdict {
        track.verdict_with(ending, selection, insertion, || {
            self.text_before(selection.loc, units_of(ending), deadline)
        })
    }

    fn check_element(&self, post: Post, deadline: Instant) -> Result<(), DeliveryError> {
        match self.holds_focus(post.popup_focus(), deadline) {
            Ok(true) => Ok(()),
            Ok(false) => Err(target_changed("another element took focus")),
            Err(reason) => {
                tracing::debug!(reason, "focus unreadable; typing goes on");
                Ok(())
            }
        }
    }

    fn holds_focus(&self, popup: PopupFocus, deadline: Instant) -> Result<bool, &'static str> {
        element::focus_in(&self.application, popup, deadline)?
            .map(|focused| self.element.equal(&focused.element))
            .ok_or("no focused element")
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
    /// The caret moved inside the field, away from the typed text.
    Moved(&'static str),
    /// Text is selected, which typing would replace.
    Selected,
}

fn judge(
    expected_caret: cf::Index,
    ending: &str,
    selection: cf::Range,
    insertion: Post,
    before: Option<&str>,
) -> Verdict {
    // A selection from the expected offset to the field's end could be
    // either a completion or the person's selection.
    if selection.len > 0 {
        return Verdict::Selected;
    }
    if selection.loc == expected_caret {
        return Verdict::Continues(selection.loc);
    }
    // A short ending can repeat elsewhere, so the closing space never
    // follows the ending to a new offset.
    if insertion.continues() && marks_place(ending, before) {
        return Verdict::Continues(selection.loc);
    }
    if selection.loc < expected_caret {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    After(cf::Index),
    Short(cf::Index),
    Unsettable(cf::Index),
    Moved(&'static str),
    Selected,
    Replacing,
    Left,
    /// Every read failed, which is no sign the caret moved.
    Unknown(&'static str),
}

impl From<Verdict> for Settled {
    fn from(verdict: Verdict) -> Self {
        match verdict {
            Verdict::Continues(caret) => Self::After(caret),
            Verdict::Behind(caret) => Self::Short(caret),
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
    mut observe: impl FnMut(Instant) -> Settled,
) -> Settled {
    let poll_until = watch_deadline.map_or(read_until, |end| end.min(read_until));
    if read_until > Instant::now() && settable(read_until) == Some(false) {
        return observe(read_until).into_unsettable();
    }
    wait_for_caret(poll_until, || observe(read_until))
}

/// Polls until the caret sits after the typed text or clearly moved. Past
/// `deadline`, the last caret seen decides.
fn wait_for_caret(deadline: Instant, mut observe: impl FnMut() -> Settled) -> Settled {
    let mut last = None;
    loop {
        let settled = match observe() {
            pending @ (Settled::Short(_) | Settled::Replacing) => {
                last = Some(pending);
                pending
            }
            unknown @ Settled::Unknown(_) => last.unwrap_or(unknown),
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
    fn judge_rejects_selections_closing_space_resync_and_short_carets() {
        let suggestion = cf::Range { loc: 5, len: 3 };
        for post in [Post::Segment, Post::Return, Post::ClosingSpace] {
            assert_eq!(judge(5, "", suggestion, post, None), Verdict::Selected);
        }
        assert_eq!(
            judge(9, " go", caret(12), Post::ClosingSpace, Some(" go")),
            Verdict::Moved("caret moved")
        );
        assert_eq!(
            judge(9, "there", caret(4), Post::Segment, None),
            Verdict::Behind(4)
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
    fn a_field_checked_only_for_focus_cannot_confirm_a_space_or_return() {
        let mut anchoring = Anchoring::Anchored(anchor_with(CaretTrack {
            tracking: Tracking::Field,
            ..typed_track()
        }));

        assert_eq!(anchoring.return_support(true), ReturnSupport::Unavailable);
        assert_eq!(anchoring.return_support(false), ReturnSupport::Unavailable);
        for post in [Post::ClosingSpace, Post::Return] {
            assert!(matches!(
                anchoring.check(post),
                Err(DeliveryError::TargetUnverified)
            ));
            assert!(matches!(
                anchoring.look(Ok(focus(1, caret(9))), post, soon()),
                Err(DeliveryError::TargetUnverified)
            ));
        }
    }

    #[test]
    fn a_segment_ends_on_its_own_text_and_the_space_on_the_segment() {
        let mut track = typed_track();
        track.after_typing(" go");
        assert_eq!(track.ending.as_deref(), Some(" go"));
        track.after_closing_space(" ");
        assert_eq!(track.ending.as_deref(), Some(" go "));
        assert_eq!(track.expected, 13);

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
            judge(5, " ", caret(10), Post::Segment, Some(" ")),
            Verdict::Moved("caret moved")
        );
        assert_eq!(
            judge(5, "he", caret(10), Post::Segment, Some("he")),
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
            assert_eq!(anchor.caret.as_ref().unwrap().expected, 12);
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
        let track = typed_track();
        for post in [Post::Segment, Post::Return] {
            assert_eq!(
                track.verdict_with("hello", caret(10), post, || Some("hello".to_owned())),
                Verdict::Continues(10)
            );
        }
        assert_eq!(
            judge(9, "lo there", caret(10), Post::Segment, Some("o therex")),
            Verdict::Moved("caret moved")
        );
    }

    #[test]
    fn an_undo_to_a_start_after_the_same_words_stops_the_return() {
        let mut track = CaretTrack::new(9);
        track.after_typing(" hello");
        let mut anchor = anchor_with(track);

        let landed = anchor.check_landed_with(Seen::Caret, Post::Return, |_, track, ending| {
            let before = || Some(" hello".to_owned());
            Settled::from(track.verdict_with(ending, caret(9), Post::Return, before))
        });

        assert!(matches!(landed, Err(DeliveryError::CaretMoved)));
    }

    fn started(focus: Focus) -> (Anchoring, RecordingField) {
        let field = RecordingField::default();
        let mut press = Anchoring::Pending;
        press.start(Ok(focus), &field);
        (press, field)
    }

    #[test]
    fn losing_focus_ends_permission_to_replace_the_original_selection() {
        let chosen = cf::Range { loc: 4, len: 3 };
        let mut press = Anchoring::Pending;
        press.start(Ok(focus(1, chosen)), &RecordingField::default());
        assert!(matches!(
            press.look(Ok(focus(2, chosen)), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            press.look(Ok(focus(1, chosen)), Post::Segment, soon()),
            Err(DeliveryError::TextSelected)
        ));
    }

    #[test]
    fn the_first_choice_never_authorizes_return_or_a_second_replacement() {
        let chosen = cf::Range { loc: 4, len: 3 };
        let (mut press, field) = started(focus(1, chosen));
        for post in [Post::ClosingSpace, Post::Return] {
            assert!(matches!(
                press.look(Ok(focus(1, chosen)), post, soon()),
                Err(DeliveryError::TextSelected)
            ));
        }
        let look = press.look(Ok(focus(1, chosen)), Post::Segment, soon());
        press.accept(look.unwrap().unwrap(), &field).unwrap();
        press.after_typing("hello", Observation::OnNextPost);
        assert!(matches!(
            press.look(Ok(focus(1, chosen)), Post::Segment, soon()),
            Err(DeliveryError::TextSelected)
        ));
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
    fn a_selection_change_seen_by_the_overlay_revokes_even_an_in_flight_replacement() {
        let chosen = cf::Range { loc: 4, len: 3 };
        let (mut press, field) = started(focus(1, chosen));
        let look = press
            .look(Ok(focus(1, chosen)), Post::Segment, soon())
            .unwrap()
            .unwrap();
        field.target_focus(&focus(1, caret(4)), true);
        assert!(matches!(
            press.accept(look, &field),
            Err(DeliveryError::TextSelected)
        ));
        assert!(matches!(
            press.look(Ok(focus(1, chosen)), Post::Segment, soon()),
            Err(DeliveryError::TextSelected)
        ));
    }

    #[test]
    fn unanswered_reads_neither_grant_nor_revoke_the_initial_range() {
        let busy = Refusal::Unreadable("read budget spent");
        for range in [caret(4), cf::Range { loc: 4, len: 3 }] {
            let (mut press, field) = started(focus(1, range));
            press.start(Err(busy), &field);
            let Anchoring::Anchored(anchor) = &press else {
                panic!("the press bound the field");
            };
            assert!(matches!(
                anchor.observed_selection(Err("read budget spent")),
                Err(Settled::Unknown(_))
            ));
            let post = if range.len == 0 {
                Post::Replay
            } else {
                Post::Segment
            };
            assert!(matches!(
                press.look(Err(busy), post, soon()),
                Err(DeliveryError::FocusUnreadable)
            ));
            let look = press
                .look(Ok(focus(1, range)), post, soon())
                .unwrap()
                .unwrap();
            assert!(matches!(look, LastLook::Initial));
            press.accept(look, &field).unwrap();

            let mut late = Anchoring::Pending;
            let field = RecordingField::default();
            late.start(Err(busy), &field);
            late.start(Ok(focus(1, range)), &field);
            assert!(late.look(Ok(focus(1, range)), post, soon()).is_err());
        }
    }

    #[test]
    fn conflicting_reads_revoke_the_original_range_even_after_a_timeout() {
        for range in [caret(4), cf::Range { loc: 4, len: 3 }] {
            for multiple in [false, true] {
                let (mut press, field) = started(focus(1, range));
                if multiple {
                    let Anchoring::Anchored(anchor) = &press else {
                        panic!("the press bound the field");
                    };
                    assert_eq!(
                        anchor.observed_selection(Ok(element::Selection::Multiple)),
                        Err(Settled::Selected)
                    );
                } else {
                    press.start(Err(Refusal::Changed("caret moved")), &field);
                    assert!(matches!(
                        press.look(Err(Refusal::Changed("caret moved")), Post::Segment, soon()),
                        Err(DeliveryError::FocusUnreadable)
                    ));
                }
                press.start(Err(Refusal::Unreadable("busy")), &field);
                let post = if range.len == 0 {
                    Post::Replay
                } else {
                    Post::Segment
                };
                assert!(press.look(Ok(focus(1, range)), post, soon()).is_err());
            }
        }
    }

    #[test]
    fn only_an_unchanged_initial_bare_caret_can_replay_a_return_once() {
        let field = RecordingField::default();
        let mut press = Anchoring::Pending;
        assert_eq!(press.return_support(false), ReturnSupport::Unavailable);
        press.start(Ok(focus(1, caret(4))), &field);
        assert_eq!(
            press.return_support(false),
            ReturnSupport::OfferAndIntercept
        );
        assert_eq!(press.return_support(true), ReturnSupport::OfferOnly);
        assert!(press.can_replay());
        let look = press
            .look(Ok(focus(1, caret(4))), Post::Replay, soon())
            .unwrap()
            .unwrap();
        press.accept(look, &field).unwrap();
        assert!(!press.can_replay());
        assert!(matches!(
            press.check(Post::Replay),
            Err(DeliveryError::TargetUnverified)
        ));

        for selection in [caret(5), cf::Range { loc: 4, len: 1 }] {
            let mut press = Anchoring::Pending;
            press.start(Ok(focus(1, caret(4))), &RecordingField::default());
            assert!(
                press
                    .look(Ok(focus(1, selection)), Post::Replay, soon())
                    .is_err()
            );
            assert!(!press.can_replay());
        }
        for selection in [caret(4), cf::Range { loc: 4, len: 1 }] {
            let mut press = Anchoring::Pending;
            let field = RecordingField::default();
            press.start(Ok(focus(1, selection)), &field);
            assert_eq!(press.can_replay(), selection.len == 0);
            press.start(Ok(focus(1, selection)), &field);
            assert!(!press.can_replay());
        }
    }

    #[test]
    fn a_terminal_must_show_movement_before_it_can_take_return() {
        let (mut press, field) = started(focus(1, caret(4)));
        press.after_typing("hello", Observation::OnNextPost);
        assert!(!press.can_replay());
        assert_eq!(press.return_support(true), ReturnSupport::OfferOnly);
        assert!(matches!(
            press.look(Ok(focus(1, caret(9))), Post::Return, soon()),
            Ok(Some(LastLook::Caret(9)))
        ));
        let look = press
            .look(Ok(focus(1, caret(9))), Post::Segment, soon())
            .unwrap()
            .unwrap();
        press.accept(look, &field).unwrap();
        assert_eq!(press.return_support(true), ReturnSupport::OfferAndIntercept);
    }

    #[test]
    fn a_return_after_an_earlier_keep_needs_a_bare_caret_at_the_exact_end() {
        use super::super::tests::composed;

        let insertion = composed(focus(1, caret(4)), "hello");
        assert!(
            insertion
                .destination
                .undo
                .as_ref()
                .unwrap()
                .before_passing()
        );
        let post = insertion
            .reserve_return(crate::delivery::ReturnIntent::Asked)
            .unwrap();
        let mut press = insertion.anchoring.into_inner();
        assert!(matches!(
            press.check(Post::Replay),
            Err(DeliveryError::TargetUnverified)
        ));
        let Anchoring::Anchored(anchor) = &mut press else {
            panic!("the press bound the field");
        };
        let track = anchor.caret.as_ref().unwrap();
        assert_eq!(
            track.verdict_with("hello", caret(15), post, || Some("hello".to_owned())),
            Verdict::Moved("caret moved")
        );
        let mut positions = [cf::Range { loc: 4, len: 5 }, caret(4), caret(9)].into_iter();
        anchor
            .check_position(post, soon(), |_, _| {
                Ok(positions.next().expect("stop at the exact bare end"))
            })
            .unwrap();
        assert!(positions.next().is_none());
        for at in [4, 10] {
            assert!(matches!(
                press.look(Ok(focus(1, caret(at))), post, soon()),
                Err(DeliveryError::TargetUnverified)
            ));
        }
        assert!(matches!(
            press.look(Ok(focus(1, cf::Range { loc: 9, len: 1 })), post, soon()),
            Err(DeliveryError::TextSelected)
        ));
        assert!(matches!(
            press.look(Ok(focus(2, caret(9))), post, soon()),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(press.look(Ok(focus(1, caret(9))), post, soon()).is_ok());
    }

    #[test]
    fn committing_a_replacement_waits_only_for_its_own_selection() {
        let replaced = cf::Range { loc: 4, len: 8 };
        let mut anchor = anchor_with(CaretTrack {
            tracking: Tracking::Replacing(replaced),
            ..CaretTrack::new(4)
        });
        let track = anchor.caret.as_mut().unwrap();
        track.after_composing("he");
        track.after_composing("llo");
        let mut positions = [replaced, cf::Range { loc: 4, len: 5 }, caret(9)].into_iter();
        anchor
            .check_position(Post::Return, soon(), |_, _| Ok(positions.next().unwrap()))
            .unwrap();
        assert!(positions.next().is_none());
        let mut displaced = [cf::Range { loc: 5, len: 2 }, caret(9)].into_iter();
        assert!(matches!(
            anchor.check_position(Post::Return, soon(), |_, _| Ok(displaced.next().unwrap())),
            Err(DeliveryError::TextSelected)
        ));
        assert_eq!(displaced.next(), Some(caret(9)));
        assert!(matches!(
            anchor.check_position(Post::Return, Instant::now(), |_, _| Ok(replaced)),
            Err(DeliveryError::TextSelected)
        ));
        assert!(
            anchor
                .check_position(Post::Return, Instant::now(), |_, _| Ok(caret(4)))
                .is_err()
        );
    }

    #[test]
    fn an_unreadable_field_before_any_text_lets_typing_go_on() {
        // Pid 1 exposes no field, so the read comes back unknown.
        let mut anchor = anchor_with(CaretTrack {
            expected: 5,
            ending: None,
            tracking: Tracking::Caret,
        });

        assert!(anchor.check(Post::Segment).is_ok());
        assert_eq!(anchor.caret.map(|track| track.expected), Some(5));
    }

    pub(super) fn focus(pid: i32, selection: cf::Range) -> Focus {
        Focus {
            application: ax::UiElement::with_app_pid(pid),
            element: ax::UiElement::with_app_pid(pid),
            shown: ShownCaret::Selection(selection),
            popup: PopupFocus::Field,
            popup_open: false,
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
    fn hiding_a_selection_does_not_clear_it() {
        for initial in [true, false] {
            let field = RecordingField::default();
            let mut press = Anchoring::Pending;
            let shown = if initial {
                ShownCaret::Blocked
            } else {
                ShownCaret::Unknown
            };
            press.start(Ok(focus_shown(shown)), &field);
            if !initial {
                assert!(press.look(Ok(document(1)), Post::Segment, soon()).is_ok());
                assert_eq!(
                    field.target_focus(&focus_shown(ShownCaret::Blocked), true),
                    TargetFocus::Blocked
                );
            }
            assert_eq!(field.target_focus(&document(1), true), TargetFocus::Blocked);
            assert!(matches!(
                press.look(Ok(document(1)), Post::Segment, soon()),
                Err(DeliveryError::TextSelected)
            ));
            assert!(
                press
                    .look(Ok(focus(1, caret(4))), Post::Segment, soon())
                    .is_ok()
            );
        }
    }

    #[test]
    fn recording_field_target_focus_tracks_bound_field_and_mid_dictation_selections() {
        let field = RecordingField::default();
        let initial = cf::Range { loc: 0, len: 3 };
        Anchoring::Pending.start(Ok(focus(1, initial)), &field);

        assert_eq!(
            field.target_focus(&focus(2, caret(0)), false),
            TargetFocus::Unknown
        );
        let chosen = focus(1, initial);
        assert_eq!(field.target_focus(&chosen, true), TargetFocus::Ready);
        let mid = focus(1, cf::Range { loc: 2, len: 4 });
        assert_eq!(field.target_focus(&mid, true), TargetFocus::Blocked);
        assert_eq!(field.target_focus(&chosen, true), TargetFocus::Blocked);
        assert_eq!(
            field.target_focus(&focus(2, caret(0)), true),
            TargetFocus::Blocked
        );
        assert_eq!(
            field.target_focus(&focus_shown(ShownCaret::Element), true),
            TargetFocus::Ready
        );
    }

    #[test]
    fn an_ignored_caret_never_blocks_the_field_it_was_bound_with() {
        let field = RecordingField::default();
        let screen = || focus_shown(ShownCaret::Ignored);
        Anchoring::Pending.start(Ok(screen()), &field);

        assert_eq!(field.target_focus(&screen(), true), TargetFocus::Ready);
        assert_eq!(
            field.target_focus(&focus(2, caret(0)), true),
            TargetFocus::Blocked
        );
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
                matches!(&anchoring, Anchoring::Anchored(Anchor { caret: Some(track), .. }) if track.expected == 4)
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
    fn a_document_bound_by_identity_alone_cannot_confirm_return() {
        let mut anchoring = Anchoring::Unavailable;
        let Ok(Some(look)) = anchoring.look(Ok(document(1)), Post::Segment, soon()) else {
            panic!("a document binds the press");
        };
        anchoring.accept(look, &RecordingField::default()).unwrap();

        assert!(matches!(
            anchoring.look(Ok(document(1)), Post::Return, soon()),
            Err(DeliveryError::TargetUnverified)
        ));
        assert!(matches!(
            anchoring.look(Ok(document(2)), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));
        assert!(matches!(
            anchoring.check(Post::ClosingSpace),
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
            expected: 9,
            ending: Some("hello".to_owned()),
            tracking: Tracking::Caret,
        }
    }

    pub(super) fn anchor_with(track: CaretTrack) -> Anchor {
        Anchor {
            ignores_caret: false,
            application: ax::UiElement::with_app_pid(1),
            element: ax::UiElement::with_app_pid(1),
            watch: None,
            caret: Some(track),
            selection: Arc::default(),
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
        let (mut press, field) = started(focus(1, caret(4)));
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
        assert_eq!(track.expected, 10);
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
            (3, &Tracking::Untested(3))
        );

        track.ending = Some("hello".to_owned());
        anchor.refresh(&focus(1, caret(7)));
        assert_eq!(anchor.caret.map(|track| track.expected), Some(3));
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
                    expected: 2,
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
    fn an_unmoving_unsettable_caret_permits_more_words_but_not_return() {
        let mut track = first_segment_at(4);
        let settled = || poll_caret(soon(), None, |_| Some(false), |_| Settled::Short(4));
        assert!(matches!(
            track.settle(settled(), Post::Return),
            Err(DeliveryError::TargetUnverified)
        ));
        track.settle(settled(), Post::Segment).unwrap();
        assert_eq!(track.tracking, Tracking::Field);

        for settable in [Some(true), None] {
            let mut reads = [Settled::Short(4), Settled::After(9)].into_iter();
            let settled = poll_caret(soon(), None, |_| settable, |_| reads.next().unwrap());
            assert_eq!(settled, Settled::After(9));
        }
    }

    #[test]
    fn a_field_that_never_stopped_reading_as_empty_takes_text_but_no_return() {
        let check = |post, evidence| {
            let mut anchor = anchor_with(first_segment_at(0));
            anchor.watch = Some(Watch::finished(evidence));
            let result = anchor.check_position(post, Instant::now(), |_, _| Ok(caret(0)));
            (result, Anchoring::Anchored(anchor))
        };

        let (result, mut hidden) = check(Post::Segment, Evidence::StillEmpty);
        result.unwrap();
        for _ in 0..2 {
            let look = hidden.look(Ok(focus(1, caret(0))), Post::Segment, soon());
            assert!(matches!(look, Ok(None)));
            hidden.after_typing(" again", Observation::OnNextPost);
        }
        assert!(matches!(
            hidden.look(Ok(focus(2, caret(0))), Post::Segment, soon()),
            Err(DeliveryError::TargetChanged)
        ));

        // A field the person cleared also reads as empty, so only the watch can tell.
        for (post, evidence) in [
            (Post::Segment, Evidence::Unconfirmed),
            (Post::Return, Evidence::StillEmpty),
            (Post::ClosingSpace, Evidence::StillEmpty),
        ] {
            assert!(matches!(
                check(post, evidence).0,
                Err(DeliveryError::TargetUnverified)
            ));
        }
    }

    #[test]
    fn only_a_sign_that_the_person_left_ends_the_press_at_its_start() {
        let field = RecordingField::default();
        let popup_of = |pid| Focus {
            popup_open: true,
            ..focus(pid, caret(4))
        };
        assert!(!field.left_field(Ok(&popup_of(2))), "nothing is bound yet");
        assert!(field.left_field(Ok(&focus(2, caret(4)))));
        Anchoring::Pending.start(Ok(focus(1, caret(4))), &field);

        assert!(!field.left_field(Ok(&popup_of(1))));
        assert!(
            !field.left_field(Ok(&focus(1, caret(4)))),
            "the popup closed"
        );
        assert!(field.left_field(Ok(&popup_of(2))));
        assert!(!field.left_field(Err(&Refusal::Unreadable("busy"))));
        assert!(field.left_field(Err(&Refusal::NoText("a button"))));
    }

    #[test]
    fn an_expired_watch_gets_one_live_read_without_restarting_the_wait() {
        let expired = Instant::now() - CATCH_UP_BUDGET;
        let remaining = soon();
        let mut reads = 0;
        let settled = poll_caret(
            remaining,
            Some(expired),
            |deadline| {
                assert_eq!(deadline, remaining);
                Some(false)
            },
            |deadline| {
                reads += 1;
                assert_eq!(reads, 1);
                assert_eq!(deadline, remaining);
                Settled::Short(4)
            },
        );
        assert_eq!(reads, 1);
        assert_eq!(settled, Settled::Unsettable(4));
    }

    #[test]
    fn a_spent_check_budget_never_waits_for_a_later_watch_deadline() {
        let spent = Instant::now();
        let mut reads = 0;
        let settled = poll_caret(
            spent,
            Some(spent + CATCH_UP_BUDGET),
            |_| panic!("the check budget is spent"),
            |deadline| {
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
