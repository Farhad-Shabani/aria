//! One timeline for both sides of a session.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(test)]
use aria_kit::audio::canonical_duration;
use aria_kit::audio::canonical_samples;

/// Where a host time falls in a session's recording. Paused time falls
/// nowhere.
#[derive(Clone, Default)]
pub(super) struct SessionClock(Arc<Mutex<Vec<Run>>>);

struct Run {
    at: Duration,
    position: u64,
    /// `None` while it runs.
    to: Option<Duration>,
}

impl Run {
    fn place(&self, at: Duration) -> u64 {
        self.position + canonical_samples(at.saturating_sub(self.at))
    }
}

impl SessionClock {
    /// `position` is where the host time `at` falls in the recording.
    pub(super) fn start(&self, at: Duration, position: u64) {
        self.lock().push(Run {
            at,
            position,
            to: None,
        });
    }

    pub(super) fn stop_at(&self, at: Duration) -> Option<u64> {
        let mut runs = self.lock();
        let run = runs.last_mut().filter(|run| run.to.is_none())?;
        run.to = Some(at);
        Some(run.place(at))
    }

    #[cfg(test)]
    pub(super) fn stop(&self, position: u64) {
        if let Some(run) = self.lock().last_mut().filter(|run| run.to.is_none()) {
            run.to = Some(run.at + canonical_duration(position.saturating_sub(run.position)));
        }
    }

    /// Until when it is known where a host time falls. A later one can still
    /// get a place once the clock runs again.
    pub(super) fn known_to(&self) -> Duration {
        let runs = self.lock();
        runs.last()
            .map_or(Duration::ZERO, |run| run.to.unwrap_or(Duration::MAX))
    }

    /// `None` while the clock stands still.
    pub(super) fn running_place(&self, at: Duration) -> Option<u64> {
        let runs = self.lock();
        let run = runs.last().filter(|run| run.to.is_none())?;
        Some(run.place(at))
    }

    /// `span` cut to the time the recording ran, each part with its place.
    pub(super) fn placed(&self, span: (Duration, Duration)) -> Vec<Placed> {
        let (from, to) = span;
        self.lock()
            .iter()
            .filter_map(|run| {
                let from = from.max(run.at);
                let to = run.to.map_or(to, |end| to.min(end));
                (from < to).then(|| Placed {
                    from,
                    to,
                    position: run.place(from),
                })
            })
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Run>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A span of host time, and where it starts in the recording.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Placed {
    pub(super) from: Duration,
    pub(super) to: Duration,
    pub(super) position: u64,
}
