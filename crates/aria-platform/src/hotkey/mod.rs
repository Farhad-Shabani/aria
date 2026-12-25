//! The Aria key: one bare modifier, read as a tap, a hold, or a combo with
//! Shift or Command.
//!
//! Bare modifiers are exactly what hotkey-registration APIs cannot capture,
//! so each platform watches the raw key event stream instead.

use std::ops::BitOr;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(target_os = "linux")]
pub use linux::LinuxHotkeyListener as PlatformHotkeyListener;
#[cfg(target_os = "macos")]
pub use macos::MacOsHotkeyListener as PlatformHotkeyListener;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!("no hotkey listener exists for this target");

/// A press held this long with no other input is a hold; released sooner,
/// it is a tap.
const HOLD_THRESHOLD: Duration = Duration::from_millis(500);

/// The Aria key: the bare modifier the daemon watches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AriaKey {
    RightOption,
    Fn,
}

/// How Modifier Keys sends the Aria key away, by key name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRemap {
    key: &'static str,
    destination: &'static str,
    senders: Vec<&'static str>,
}

impl KeyRemap {
    pub fn key(&self) -> &'static str {
        self.key
    }

    pub fn destination(&self) -> &'static str {
        self.destination
    }

    /// The keyboard may lack some of these keys.
    pub fn senders(&self) -> &[&'static str] {
        &self.senders
    }
}

/// The modifiers that can join a press, as held at one instant. Control
/// makes no combo; it is watched so that it voids one. Option and Fn are
/// not watched, so they neither join nor void.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Modifiers(u8);

impl Modifiers {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const SHIFT: Self = Self(1);
    pub(crate) const CONTROL: Self = Self(1 << 1);
    /// Command on macOS, Super on Linux.
    pub(crate) const COMMAND: Self = Self(1 << 2);

    fn is_empty(self) -> bool {
        self == Self::NONE
    }
}

impl BitOr for Modifiers {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The Aria key held with Shift or Command alone. What a combo runs is the
/// client's choice, read off the settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combo {
    Shift,
    Command,
}

impl Combo {
    /// None for Control, or for two modifiers at once.
    fn from_modifiers(modifiers: Modifiers) -> Option<Self> {
        match modifiers {
            Modifiers::SHIFT => Some(Self::Shift),
            Modifiers::COMMAND => Some(Self::Command),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum KeyEvent {
    AriaDown {
        held: Modifiers,
    },
    AriaUp,
    /// A modifier went down or up; `held` is every one now down.
    Modifiers {
        held: Modifiers,
    },
    /// Another key going down. Each listener decides which input counts: the
    /// Mac drops software keystrokes, and Linux reads a remapper's virtual
    /// keyboard as a real one.
    KeyDown,
    MouseDown,
}

/// A key pressed with no modifier that a dictation may take, so it never
/// reaches the app in front.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BareKey {
    Return,
    Escape,
}

/// Input observed on the tap that cannot be swallowed, reported so an active
/// dictation undo can run or step aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapNotice {
    EscapeHeld,
    EscapeReleased,
    Edit,
    Other,
    /// A click, or a key from the person or another program, is about to reach
    /// the app. A key waits until the observer returns.
    Passing,
    Reset,
}

/// What became of an input the listener asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// Nothing took it, so it reaches the app.
    No,
    /// Swallowed. The Aria key's press goes on.
    KeepingPress,
    /// Swallowed, and the Aria key's press is void, as typing voids it.
    VoidingPress,
}

/// What the key's press stream means. Other input while the key is down
/// makes the press a shortcut, never a trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// A clean press shorter than the hold threshold.
    Tap,
    /// The key has been held past the threshold with no other input.
    /// Exactly one of `HoldEnded` and `HoldCancelled` follows.
    HoldStarted,
    /// The held key came up.
    HoldEnded,
    /// Other input arrived, or the release was lost, during a hold.
    HoldCancelled,
    /// The key came up after a combo, with no other input in between.
    Combo(Combo),
}

#[derive(Debug, Clone, Copy)]
enum State {
    Up,
    /// A clean press: a tap, or a hold once the threshold passes.
    Down {
        since: Instant,
    },
    /// A modifier joined before the threshold, so the press can no longer
    /// become a hold. `modifiers` gathers every one that joins.
    Joined {
        modifiers: Modifiers,
    },
    Holding,
}

/// Press grammar over the raw key stream. Time passes for it only through
/// `tick`, so a hold starts when the caller looks, never sooner.
pub(crate) struct PressDetector {
    state: State,
}

impl PressDetector {
    pub(crate) fn new() -> Self {
        Self { state: State::Up }
    }

    /// Feeds one monitored event, stamped with when it arrived.
    pub(crate) fn handle(&mut self, event: KeyEvent, at: Instant) -> Option<Press> {
        match event {
            KeyEvent::AriaDown { held } => self.press(held, at),
            KeyEvent::AriaUp => self.release(at),
            KeyEvent::Modifiers { held } => {
                self.join(held, at);
                None
            }
            KeyEvent::KeyDown | KeyEvent::MouseDown => self.other_input(event),
        }
    }

    /// Promotes a long enough press to a hold. Call whenever `hold_deadline`
    /// has passed.
    pub(crate) fn tick(&mut self, at: Instant) -> Option<Press> {
        match self.state {
            State::Down { since } if at.duration_since(since) >= HOLD_THRESHOLD => {
                self.state = State::Holding;
                Some(Press::HoldStarted)
            }
            State::Up | State::Down { .. } | State::Joined { .. } | State::Holding => None,
        }
    }

    /// When the current press becomes a hold; `None` unless one is pending.
    pub(crate) fn hold_deadline(&self) -> Option<Instant> {
        match self.state {
            State::Down { since } => Some(since + HOLD_THRESHOLD),
            State::Up | State::Joined { .. } | State::Holding => None,
        }
    }

    /// Forgets the key's state, for when the platform may have dropped its
    /// release. A hold in progress is cancelled rather than left running.
    pub(crate) fn reset(&mut self) -> Option<Press> {
        let lost_hold = matches!(self.state, State::Holding);
        self.state = State::Up;
        lost_hold.then_some(Press::HoldCancelled)
    }

    /// A down edge while already down means the release was lost. A
    /// modifier already held joins the press, so either order makes a combo.
    fn press(&mut self, held: Modifiers, at: Instant) -> Option<Press> {
        let lost_hold = matches!(self.state, State::Holding);
        self.state = if held.is_empty() {
            State::Down { since: at }
        } else {
            State::Joined { modifiers: held }
        };
        lost_hold.then_some(Press::HoldCancelled)
    }

    /// A modifier pressed after the threshold leaves a clean press to become
    /// a hold, even when `tick` has not looked yet. Once joined, every later
    /// modifier counts, so a second one voids the combo.
    fn join(&mut self, held: Modifiers, at: Instant) {
        match &mut self.state {
            State::Down { since }
                if !held.is_empty() && at.duration_since(*since) < HOLD_THRESHOLD =>
            {
                self.state = State::Joined { modifiers: held };
            }
            State::Joined { modifiers } => *modifiers = *modifiers | held,
            State::Up | State::Down { .. } | State::Holding => {}
        }
    }

    fn release(&mut self, at: Instant) -> Option<Press> {
        let press = match self.state {
            State::Down { since } if at.duration_since(since) < HOLD_THRESHOLD => Some(Press::Tap),
            State::Down { .. } => {
                // The press outgrew a tap before `tick` looked, so no hold
                // began; there is nothing to end.
                tracing::info!(
                    trigger = "hotkey",
                    "press dropped: released as a hold began"
                );
                None
            }
            State::Joined { modifiers } => {
                let combo = Combo::from_modifiers(modifiers);
                if combo.is_none() {
                    tracing::info!(
                        trigger = "hotkey",
                        ?modifiers,
                        "press voided: the modifiers held make no combo"
                    );
                }
                combo.map(Press::Combo)
            }
            State::Holding => Some(Press::HoldEnded),
            State::Up => None,
        };
        self.state = State::Up;
        press
    }

    /// Other input while the key is down spends the press: it was a
    /// shortcut, not a trigger.
    fn other_input(&mut self, event: KeyEvent) -> Option<Press> {
        let press = match self.state {
            State::Down { .. } | State::Joined { .. } => None,
            State::Holding => Some(Press::HoldCancelled),
            State::Up => return None,
        };
        self.state = State::Up;
        tracing::info!(
            trigger = "hotkey",
            ?event,
            "press voided: other input while the hotkey was held"
        );
        press
    }
}

/// What a platform listener reports while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerEvent {
    /// The key is being watched.
    Armed,
    /// The platform refused the watch until the user grants a permission.
    AwaitingPermission,
    /// macOS trusts the process for Accessibility, yet the taps did not arm.
    TapRefused(TapRefusal),
    /// The listener has no usable device with the key, or cannot watch the
    /// key at all. Changing the key or the devices can arm it again.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    KeyUnavailable,
    Press(Press),
}

impl ListenerEvent {
    /// None for a press, which says nothing about the state.
    pub fn state(&self) -> Option<HotkeyState> {
        match self {
            Self::Armed => Some(HotkeyState::Armed),
            Self::AwaitingPermission => Some(HotkeyState::AwaitingPermission),
            Self::TapRefused(refusal) if !refusal.listen_access => {
                Some(HotkeyState::AwaitingListenAccess)
            }
            Self::TapRefused(_) => Some(HotkeyState::Refused),
            Self::KeyUnavailable => Some(HotkeyState::KeyUnavailable),
            Self::Press(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyState {
    Armed,
    AwaitingPermission,
    /// Turning on Input Monitoring arms the key.
    AwaitingListenAccess,
    /// No permission explains this refusal.
    Refused,
    KeyUnavailable,
}

/// macOS gives no reason when it refuses a tap. This keeps what is known: the
/// step that failed, and the input permissions macOS reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapRefusal {
    step: &'static str,
    listen_access: bool,
    post_access: bool,
}

impl TapRefusal {
    #[cfg(any(test, feature = "test-util"))]
    pub fn for_test(listen_access: bool, post_access: bool) -> Self {
        Self {
            step: "listener tap",
            listen_access,
            post_access,
        }
    }

    pub fn step(&self) -> &'static str {
        self.step
    }

    /// System Settings lists this permission as Input Monitoring.
    pub fn listen_access(&self) -> bool {
        self.listen_access
    }

    pub fn post_access(&self) -> bool {
        self.post_access
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A_TAP: Duration = Duration::from_millis(120);

    /// A detector plus a clock the test advances by hand.
    struct Keyboard {
        detector: PressDetector,
        now: Instant,
    }

    impl Keyboard {
        fn new() -> Self {
            Self {
                detector: PressDetector::new(),
                now: Instant::now(),
            }
        }

        fn down(&mut self, held: Modifiers) -> Option<Press> {
            self.detector.handle(KeyEvent::AriaDown { held }, self.now)
        }

        fn up_after(&mut self, held: Duration) -> Option<Press> {
            self.now += held;
            self.detector.handle(KeyEvent::AriaUp, self.now)
        }

        fn modifiers(&mut self, held: Modifiers) -> Option<Press> {
            self.detector.handle(KeyEvent::Modifiers { held }, self.now)
        }

        fn tick_after(&mut self, held: Duration) -> Option<Press> {
            self.now += held;
            self.detector.tick(self.now)
        }

        fn other_key(&mut self) -> Option<Press> {
            self.detector.handle(KeyEvent::KeyDown, self.now)
        }

        fn mouse(&mut self) -> Option<Press> {
            self.detector.handle(KeyEvent::MouseDown, self.now)
        }
    }

    #[test]
    fn a_short_press_is_a_tap() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.down(Modifiers::NONE), None);
        assert_eq!(keyboard.tick_after(A_TAP), None);
        assert_eq!(keyboard.up_after(Duration::ZERO), Some(Press::Tap));
    }

    #[test]
    fn a_press_becomes_a_hold_at_the_threshold_and_ends_on_release() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.down(Modifiers::NONE), None);
        assert_eq!(
            keyboard.detector.hold_deadline(),
            Some(keyboard.now + HOLD_THRESHOLD)
        );
        assert_eq!(
            keyboard.tick_after(HOLD_THRESHOLD),
            Some(Press::HoldStarted)
        );
        assert_eq!(keyboard.detector.hold_deadline(), None);
        assert_eq!(keyboard.tick_after(A_TAP), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::HoldEnded));
    }

    #[test]
    fn a_release_past_the_threshold_before_any_tick_reports_nothing() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        assert_eq!(keyboard.up_after(HOLD_THRESHOLD), None);
    }

    #[test]
    fn other_input_before_the_threshold_spends_the_press_silently() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        assert_eq!(keyboard.other_key(), None);
        assert_eq!(keyboard.detector.hold_deadline(), None);
        assert_eq!(keyboard.tick_after(HOLD_THRESHOLD), None);
        assert_eq!(keyboard.up_after(A_TAP), None);
    }

    #[test]
    fn other_input_during_a_hold_cancels_it() {
        for other_input in [Keyboard::other_key, Keyboard::mouse] {
            let mut keyboard = Keyboard::new();
            keyboard.down(Modifiers::NONE);
            keyboard.tick_after(HOLD_THRESHOLD);
            assert_eq!(other_input(&mut keyboard), Some(Press::HoldCancelled));
            assert_eq!(keyboard.up_after(A_TAP), None);
        }
    }

    #[test]
    fn a_lost_release_cancels_the_hold_and_starts_a_fresh_press() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.tick_after(HOLD_THRESHOLD);
        assert_eq!(keyboard.down(Modifiers::NONE), Some(Press::HoldCancelled));
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::Tap));
    }

    #[test]
    fn a_reset_cancels_a_hold_and_forgets_a_press() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.tick_after(HOLD_THRESHOLD);
        assert_eq!(keyboard.detector.reset(), Some(Press::HoldCancelled));
        assert_eq!(keyboard.up_after(A_TAP), None);
        keyboard.down(Modifiers::NONE);
        assert_eq!(keyboard.detector.reset(), None);
        assert_eq!(keyboard.detector.hold_deadline(), None);
    }

    #[test]
    fn a_spent_press_does_not_poison_the_next_one() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.other_key();
        keyboard.up_after(A_TAP);
        assert_eq!(keyboard.down(Modifiers::NONE), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::Tap));
    }

    #[test]
    fn modifiers_while_the_key_is_up_are_ignored() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.modifiers(Modifiers::SHIFT), None);
        assert_eq!(keyboard.modifiers(Modifiers::NONE), None);
        assert_eq!(keyboard.detector.hold_deadline(), None);
    }

    #[test]
    fn input_while_the_key_is_up_is_ignored() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.other_key(), None);
        assert_eq!(keyboard.mouse(), None);
        assert_eq!(keyboard.down(Modifiers::NONE), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::Tap));
    }

    #[test]
    fn a_modifier_tapped_during_the_press_makes_its_combo() {
        for (modifier, combo) in [
            (Modifiers::SHIFT, Combo::Shift),
            (Modifiers::COMMAND, Combo::Command),
        ] {
            let mut keyboard = Keyboard::new();
            keyboard.down(Modifiers::NONE);
            assert_eq!(keyboard.modifiers(modifier), None);
            assert_eq!(keyboard.modifiers(Modifiers::NONE), None);
            assert_eq!(
                keyboard.up_after(A_TAP),
                Some(Press::Combo(combo)),
                "{combo:?}"
            );
        }
    }

    #[test]
    fn a_modifier_held_before_the_press_makes_a_combo() {
        let mut keyboard = Keyboard::new();
        assert_eq!(keyboard.down(Modifiers::SHIFT), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::Combo(Combo::Shift)));
    }

    #[test]
    fn a_combo_never_becomes_a_hold() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.modifiers(Modifiers::SHIFT);
        assert_eq!(keyboard.detector.hold_deadline(), None);
        assert_eq!(keyboard.tick_after(HOLD_THRESHOLD * 2), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::Combo(Combo::Shift)));
    }

    #[test]
    fn a_key_typed_during_a_combo_voids_it() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.modifiers(Modifiers::COMMAND);
        assert_eq!(keyboard.other_key(), None);
        assert_eq!(keyboard.up_after(A_TAP), None);
    }

    #[test]
    fn a_second_modifier_voids_a_combo_even_past_the_threshold() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.modifiers(Modifiers::SHIFT);
        keyboard.now += HOLD_THRESHOLD;
        keyboard.modifiers(Modifiers::SHIFT | Modifiers::CONTROL);
        assert_eq!(keyboard.up_after(A_TAP), None);
    }

    #[test]
    fn control_or_two_modifiers_make_no_combo() {
        for held in [
            Modifiers::CONTROL,
            Modifiers::SHIFT | Modifiers::COMMAND,
            Modifiers::SHIFT | Modifiers::CONTROL,
        ] {
            let mut keyboard = Keyboard::new();
            keyboard.down(held);
            assert_eq!(keyboard.up_after(A_TAP), None, "{held:?}");
        }
    }

    #[test]
    fn a_modifier_past_the_threshold_leaves_the_hold_to_start() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.now += HOLD_THRESHOLD;
        assert_eq!(keyboard.modifiers(Modifiers::SHIFT), None);
        assert_eq!(
            keyboard.tick_after(Duration::ZERO),
            Some(Press::HoldStarted)
        );
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::HoldEnded));
    }

    #[test]
    fn a_modifier_during_a_hold_is_ignored() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::NONE);
        keyboard.tick_after(HOLD_THRESHOLD);
        assert_eq!(keyboard.modifiers(Modifiers::SHIFT), None);
        assert_eq!(keyboard.up_after(A_TAP), Some(Press::HoldEnded));
    }

    #[test]
    fn a_reset_forgets_a_combo() {
        let mut keyboard = Keyboard::new();
        keyboard.down(Modifiers::SHIFT);
        assert_eq!(keyboard.detector.reset(), None);
        assert_eq!(keyboard.up_after(A_TAP), None);
    }

    #[test]
    fn a_refusal_without_listen_access_awaits_listen_access() {
        let refused = ListenerEvent::TapRefused(TapRefusal::for_test(false, true));

        assert_eq!(refused.state(), Some(HotkeyState::AwaitingListenAccess));
    }

    #[test]
    fn a_refusal_with_listen_access_is_refused() {
        let refused = ListenerEvent::TapRefused(TapRefusal::for_test(true, true));

        assert_eq!(refused.state(), Some(HotkeyState::Refused));
    }
}
