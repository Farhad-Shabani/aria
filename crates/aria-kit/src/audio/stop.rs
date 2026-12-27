//! How a running capture learns it should end.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::cancel::CancelToken;

/// The capture-side stop check. Owned by the capture worker, which drops it
/// the moment recording ends — owners can rely on that drop for cleanup.
pub struct StopSignal(Box<dyn Fn() -> bool + Send>);

impl StopSignal {
    /// A capture that only its mode or timeout ends.
    pub fn never() -> Self {
        Self(Box::new(|| false))
    }

    pub fn from_fn(should_stop: impl Fn() -> bool + Send + 'static) -> Self {
        Self(Box::new(should_stop))
    }

    pub fn should_stop(&self) -> bool {
        (self.0)()
    }
}

impl From<CancelToken> for StopSignal {
    fn from(cancel: CancelToken) -> Self {
        Self::from_fn(move || cancel.is_cancelled())
    }
}

impl From<Stopper> for StopSignal {
    fn from(stopper: Stopper) -> Self {
        Self::from_fn(move || stopper.is_stopped())
    }
}

/// A handle that ends a recording from anywhere: clone it, hand it to a
/// hotkey or UI, call `stop()`.
#[derive(Clone, Debug, Default)]
pub struct Stopper(Arc<Stop>);

#[derive(Debug, Default)]
struct Stop {
    clock: Option<fn() -> Duration>,
    requested: AtomicBool,
    at: OnceLock<Duration>,
}

impl Stopper {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn timed(clock: fn() -> Duration) -> Self {
        Self(Arc::new(Stop {
            clock: Some(clock),
            ..Stop::default()
        }))
    }

    /// Whether this call stopped it. `false` if it was already stopped.
    pub fn stop(&self) -> bool {
        if self.0.requested.swap(true, Ordering::AcqRel) {
            return false;
        }
        // A reader must see Stop even while the clock is being sampled.
        if let Some(clock) = self.0.clock {
            self.0.at.get_or_init(clock);
        }
        true
    }

    pub fn is_stopped(&self) -> bool {
        self.0.requested.load(Ordering::Acquire)
    }

    pub fn stopped_at(&self) -> Option<Duration> {
        if !self.is_stopped() {
            return None;
        }
        Some(*self.0.at.get_or_init(self.0.clock?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_stays_quiet() {
        assert!(!StopSignal::never().should_stop());
    }

    #[test]
    fn a_stopper_reaches_the_signal_through_a_clone() {
        let stopper = Stopper::new();
        let signal = StopSignal::from(stopper.clone());

        assert!(!signal.should_stop());
        stopper.stop();
        assert!(signal.should_stop());
    }

    #[test]
    fn only_the_first_stop_reads_the_clock() {
        use std::sync::atomic::AtomicU64;

        static NOW: AtomicU64 = AtomicU64::new(1);
        let stopper = Stopper::timed(|| Duration::from_secs(NOW.fetch_add(1, Ordering::Relaxed)));
        assert_eq!(stopper.stopped_at(), None);
        assert!(stopper.stop());
        assert!(!stopper.stop());
        assert_eq!(stopper.stopped_at(), Some(Duration::from_secs(1)));
        assert_eq!(NOW.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn capture_stops_before_the_clock_returns() {
        static SAMPLED: OnceLock<()> = OnceLock::new();
        static RELEASE: OnceLock<()> = OnceLock::new();
        let stopper = Stopper::timed(|| {
            SAMPLED.set(()).unwrap();
            RELEASE.wait();
            Duration::from_secs(7)
        });
        std::thread::scope(|scope| {
            scope.spawn(|| stopper.stop());
            SAMPLED.wait();
            let stopped = stopper.is_stopped();
            RELEASE.set(()).unwrap();
            assert!(stopped);
            assert_eq!(stopper.stopped_at(), Some(Duration::from_secs(7)));
        });
    }

    #[test]
    fn a_cancel_token_reads_through() {
        let cancel = CancelToken::new();
        let signal = StopSignal::from(cancel.clone());

        assert!(!signal.should_stop());
        cancel.cancel();
        assert!(signal.should_stop());
    }
}
