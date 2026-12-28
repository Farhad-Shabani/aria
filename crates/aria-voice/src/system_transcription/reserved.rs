//! Host time that belongs to another recording of Aria's, such as a dictation.
//! Your side of a session never stores it.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aria_kit::audio::Microphone;
use aria_platform::power;

/// How long before its first audio arrives an iPhone or Watch is taken to have
/// begun recording. That audio comes late and carries no time.
pub(super) const REMOTE_REACH: Duration = Duration::from_secs(3);
/// How long Aria keeps a range after its end. What your side heard can wait
/// through a long pause before the call is proven.
const KEPT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Default)]
pub struct ReservedAudio(Arc<Mutex<Ranges>>);

#[derive(Default)]
struct Ranges {
    last_id: u64,
    held: Arc<Vec<Reserved>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Reserved {
    pub(super) id: u64,
    pub(super) from: Duration,
    /// `None` while its recording runs.
    pub(super) to: Option<Duration>,
}

/// A recording on this Mac can't reserve anything before `to` any more. One
/// from an iPhone or Watch still can.
#[derive(Default)]
pub(super) struct Settled {
    pub(super) to: Duration,
    reserved: Arc<Vec<Reserved>>,
    indexed_from: Duration,
    blocked: Vec<(Duration, Duration)>,
}

/// Reserves what the microphone hears until it drops.
pub struct Reservation {
    ranges: ReservedAudio,
    id: u64,
}

impl ReservedAudio {
    /// For a recording on this Mac. Call this before its capture starts.
    pub fn reserve(&self) -> Reservation {
        self.reserve_at(power::time_awake, Microphone::REACH)
    }

    /// For audio that an iPhone or Watch sent.
    pub fn reserve_remote(&self) -> Reservation {
        self.reserve_at(power::time_awake, REMOTE_REACH)
    }

    /// Reads the time under the lock, so a recording on this Mac never reserves
    /// audio that was settled earlier.
    fn reserve_at(&self, now: impl Fn() -> Duration, reach: Duration) -> Reservation {
        let mut ranges = self.lock();
        let now = now();
        ranges.last_id += 1;
        let id = ranges.last_id;
        let held = Arc::make_mut(&mut ranges.held);
        held.retain(|range| range.to.is_none_or(|to| to + KEPT > now));
        held.push(Reserved {
            id,
            from: now.saturating_sub(reach),
            to: None,
        });
        Reservation {
            ranges: self.clone(),
            id,
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn is_held(&self) -> bool {
        self.lock().held.iter().any(|range| range.to.is_none())
    }

    fn end(&self, id: u64, now: impl Fn() -> Duration) {
        let mut ranges = self.lock();
        let now = now();
        let held = Arc::make_mut(&mut ranges.held);
        if let Some(range) = held.iter_mut().rev().find(|range| range.id == id) {
            range.to = Some(now);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Ranges> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.ranges.end(self.id, power::time_awake);
    }
}

impl Settled {
    pub(super) fn refresh(&mut self, source: &ReservedAudio, from: Duration) {
        self.refresh_at(source, from, power::time_awake);
    }

    fn refresh_at(&mut self, source: &ReservedAudio, from: Duration, now: impl Fn() -> Duration) {
        let ranges = source.lock();
        self.to = now().saturating_sub(Microphone::REACH);
        if from >= self.indexed_from && Arc::ptr_eq(&self.reserved, &ranges.held) {
            return;
        }
        self.reserved = Arc::clone(&ranges.held);
        drop(ranges);
        self.index_from(from);
    }

    fn index_from(&mut self, from: Duration) {
        self.indexed_from = from;
        self.blocked.clear();
        if from == Duration::MAX {
            return;
        }
        self.blocked
            .extend(self.reserved.iter().filter_map(|range| {
                let to = range.to.unwrap_or(Duration::MAX);
                (to > from).then_some((range.from, to))
            }));
        // Remote recordings reach further back, so ID order isn't time order.
        self.blocked.sort_unstable();
        self.blocked.dedup_by(|next, previous| {
            if next.0 > previous.1 {
                return false;
            }
            previous.1 = previous.1.max(next.1);
            true
        });
    }

    pub(super) fn after(&self, id: u64) -> &[Reserved] {
        if self.reserved.last().is_none_or(|last| last.id <= id) {
            return &[];
        }
        &self.reserved[self.reserved.partition_point(|range| range.id <= id)..]
    }

    pub(super) fn free(
        &self,
        (mut from, to): (Duration, Duration),
    ) -> impl Iterator<Item = (Duration, Duration)> + '_ {
        let first = self.blocked.partition_point(|&(_, end)| end <= from);
        self.blocked[first..]
            .iter()
            .copied()
            .take_while(move |&(start, _)| start < to)
            .chain(std::iter::once((to, to)))
            .filter_map(move |(start, end)| {
                let free = (from, start);
                from = end;
                (free.0 < free.1).then_some(free)
            })
    }

    #[cfg(test)]
    pub(super) fn with_ranges(ranges: impl IntoIterator<Item = Reserved>) -> Self {
        let mut settled = Self {
            to: Duration::MAX,
            reserved: Arc::new(ranges.into_iter().collect()),
            ..Self::default()
        };
        settled.index_from(Duration::ZERO);
        settled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    #[test]
    fn a_press_takes_only_what_was_not_settled_yet() {
        let reserved = ReservedAudio::default();
        let mut settled = Settled::default();
        settled.refresh_at(&reserved, Duration::ZERO, || 10 * SECOND);
        let before = settled.to;
        let press = reserved.reserve_at(|| 10 * SECOND, Microphone::REACH);
        settled.refresh_at(&reserved, Duration::ZERO, || 12 * SECOND);
        assert_eq!(before, settled.reserved[0].from);
        assert_eq!(
            settled.free((8 * SECOND, 11 * SECOND)).collect::<Vec<_>>(),
            [(8 * SECOND, 9 * SECOND)]
        );

        reserved.end(press.id, || 13 * SECOND);
        settled.refresh_at(&reserved, Duration::ZERO, || 20 * SECOND);
        assert_eq!(
            settled.free((8 * SECOND, 15 * SECOND)).collect::<Vec<_>>(),
            [(8 * SECOND, 9 * SECOND), (13 * SECOND, 15 * SECOND)]
        );
    }

    #[test]
    fn a_range_is_forgotten_only_long_after_its_end() {
        let reserved = ReservedAudio::default();
        let running = reserved.reserve_at(|| SECOND, Microphone::REACH);
        let ended = reserved.reserve_at(|| SECOND, Microphone::REACH);
        reserved.end(ended.id, || 2 * SECOND);
        let _soon = reserved.reserve_at(|| 3_600 * SECOND, Microphone::REACH);
        assert_eq!(reserved.lock().held.len(), 3);
        let _late = reserved.reserve_at(|| 2 * KEPT, Microphone::REACH);
        let ranges = reserved.lock();
        let left = &ranges.held;
        assert!(left.iter().any(|range| range.id == running.id));
        assert!(left.iter().all(|range| range.id != ended.id));
    }

    #[test]
    fn old_presses_stay_out_of_the_audio_index_but_new_remote_ranges_can_reach_back() {
        let source = ReservedAudio::default();
        let mut old = Vec::new();
        for second in 1..=100 {
            let press = source.reserve_at(|| second * SECOND, Microphone::REACH);
            source.end(press.id, || second * SECOND);
            old.push(press);
        }
        let mut settled = Settled::default();
        let from = 110 * SECOND;
        settled.refresh_at(&source, from, || 111 * SECOND);
        assert!(settled.blocked.is_empty());
        let snapshot = Arc::clone(&settled.reserved);
        settled.refresh_at(&source, from, || 112 * SECOND);
        assert!(Arc::ptr_eq(&snapshot, &settled.reserved));
        assert_eq!(settled.to, 111 * SECOND);

        let press = source.reserve_at(|| 112 * SECOND, Microphone::REACH);
        let phone = source.reserve_at(|| 112 * SECOND, REMOTE_REACH);
        source.end(phone.id, || 113 * SECOND);
        source.end(press.id, || 114 * SECOND);
        settled.refresh_at(&source, Duration::MAX, || 115 * SECOND);
        assert_eq!(settled.after(100)[1].from, 109 * SECOND);
        settled.refresh_at(&source, from, || 115 * SECOND);
        assert_eq!(
            settled.free((from, 115 * SECOND)).collect::<Vec<_>>(),
            [(114 * SECOND, 115 * SECOND)]
        );
    }
}
