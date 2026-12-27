use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::side::Side;

const LONGEST_WAIT: Duration = Duration::from_secs(12);

pub(super) struct Interleave<T> {
    theirs: Lane<T>,
    /// `None` until your side has any audio.
    yours: Option<Lane<T>>,
}

struct Lane<T> {
    waiting: VecDeque<Waiting<T>>,
    /// Nothing it still says starts before here.
    reached: u64,
}

struct Waiting<T> {
    from: u64,
    /// How far the other side must be heard first.
    clear_at: u64,
    since: Instant,
    said: T,
}

impl<T> Default for Interleave<T> {
    fn default() -> Self {
        Self {
            theirs: Lane::from(0),
            yours: None,
        }
    }
}

impl<T> Lane<T> {
    fn from(reached: u64) -> Self {
        Self {
            waiting: VecDeque::new(),
            reached,
        }
    }

    fn first_from(&self) -> Option<u64> {
        self.waiting.front().map(|first| first.from)
    }
}

impl<T> Interleave<T> {
    pub(super) fn open_yours(&mut self, at: u64) {
        self.yours.get_or_insert_with(|| Lane::from(at));
    }

    pub(super) fn has_yours(&self) -> bool {
        self.yours.is_some()
    }

    /// Nothing of yours that is still to come starts before here. `None` until
    /// your side has any audio.
    pub(super) fn yours_from(&self) -> Option<u64> {
        let yours = self.yours.as_ref()?;
        let first = yours.first_from().unwrap_or(u64::MAX);
        Some(first.min(yours.reached))
    }

    /// `said` starts at `from`. It goes once the other side is heard to
    /// `clear_at`, which is no earlier than `from`.
    pub(super) fn push(&mut self, side: Side, from: u64, clear_at: u64, now: Instant, said: T) {
        let lane = match side {
            Side::Theirs => &mut self.theirs,
            Side::Yours => self.yours.get_or_insert_with(|| Lane::from(from)),
        };
        lane.waiting.push_back(Waiting {
            from,
            clear_at,
            since: now,
            said,
        });
    }

    pub(super) fn reach(&mut self, side: Side, to: u64) {
        let lane = match side {
            Side::Theirs => Some(&mut self.theirs),
            Side::Yours => self.yours.as_mut(),
        };
        if let Some(lane) = lane {
            lane.reached = lane.reached.max(to);
        }
    }

    pub(super) fn end_yours(&mut self) {
        self.reach(Side::Yours, u64::MAX);
    }

    pub(super) fn waiting_theirs(&self) -> impl Iterator<Item = &T> {
        self.theirs.waiting.iter().map(|waiting| &waiting.said)
    }

    pub(super) fn next(&mut self, now: Instant) -> Option<(Side, T)> {
        self.take(|first, other| {
            first.clear_at <= other.reached || now.duration_since(first.since) >= LONGEST_WAIT
        })
    }

    /// The next one, without waiting. Only for when neither side will say more.
    pub(super) fn rest(&mut self) -> Option<(Side, T)> {
        self.take(|_, _| true)
    }

    fn take(&mut self, may_go: impl Fn(&Waiting<T>, &Lane<T>) -> bool) -> Option<(Side, T)> {
        let Some(yours) = &mut self.yours else {
            return Some((Side::Theirs, self.theirs.waiting.pop_front()?.said));
        };
        let theirs = &mut self.theirs;
        let (side, lane, other) = match (theirs.first_from(), yours.first_from()) {
            (None, None) => return None,
            (Some(their), Some(your)) if your < their => (Side::Yours, yours, theirs),
            (Some(_), _) => (Side::Theirs, theirs, yours),
            (None, Some(_)) => (Side::Yours, yours, theirs),
        };
        let goes = lane.waiting.front().is_some_and(|first| {
            // Each side comes in order, so nothing earlier can follow this.
            let is_clear = other
                .waiting
                .back()
                .is_some_and(|last| last.from >= first.clear_at);
            is_clear || may_go(first, other)
        });
        if !goes {
            return None;
        }
        Some((side, lane.waiting.pop_front()?.said))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Side::{Theirs, Yours};

    fn all(interleave: &mut Interleave<&'static str>, now: Instant) -> Vec<&'static str> {
        std::iter::from_fn(|| interleave.next(now))
            .map(|(_, said)| said)
            .collect()
    }

    #[test]
    fn a_segment_waits_until_the_other_side_is_heard_past_its_start() {
        let now = Instant::now();
        let mut both = Interleave::default();
        both.push(Theirs, 5, 5, now, "alone");
        assert_eq!(all(&mut both, now), ["alone"]);

        both.open_yours(10);
        both.push(Theirs, 20, 20, now, "theirs");
        assert!(all(&mut both, now).is_empty());
        both.push(Yours, 15, 15, now, "yours");
        both.reach(Theirs, 20);
        assert_eq!(all(&mut both, now), ["yours"]);
        both.reach(Yours, 19);
        assert!(all(&mut both, now).is_empty());
        both.reach(Yours, 20);
        assert_eq!(all(&mut both, now), ["theirs"]);
    }

    #[test]
    fn a_side_that_falls_behind_delays_the_other_only_so_long() {
        let now = Instant::now();
        let mut both = Interleave::default();
        both.open_yours(0);
        both.push(Theirs, 20, 20, now, "theirs");
        assert!(all(&mut both, now + LONGEST_WAIT / 2).is_empty());
        assert_eq!(all(&mut both, now + LONGEST_WAIT), ["theirs"]);
    }

    #[test]
    fn a_segment_that_must_know_what_follows_waits_for_that_too() {
        let now = Instant::now();
        let mut both = Interleave::default();
        both.open_yours(0);
        both.push(Yours, 10, 30, now, "yours");
        both.push(Theirs, 12, 12, now, "theirs");
        both.reach(Theirs, 20);
        assert!(all(&mut both, now).is_empty());
        both.push(Theirs, 29, 29, now, "more");
        assert!(all(&mut both, now).is_empty());
        both.push(Theirs, 30, 30, now, "past it");
        assert_eq!(both.next(now).map(|(_, said)| said), Some("yours"));

        let mut both = Interleave::default();
        both.open_yours(0);
        both.push(Yours, 10, 30, now, "yours");
        both.push(Theirs, 12, 12, now, "theirs");
        assert_eq!(
            both.waiting_theirs().copied().collect::<Vec<_>>(),
            ["theirs"]
        );
        both.reach(Theirs, 30);
        both.end_yours();
        assert_eq!(all(&mut both, now), ["yours", "theirs"]);
    }

    #[test]
    fn what_still_waits_at_the_end_comes_out_in_order() {
        let now = Instant::now();
        let mut both = Interleave::default();
        both.open_yours(0);
        for (side, from, said) in [(Theirs, 30, "c"), (Yours, 10, "a"), (Yours, 20, "b")] {
            both.push(side, from, from, now, said);
        }
        let rest: Vec<_> = std::iter::from_fn(|| both.rest()).collect();
        assert_eq!(rest, [(Yours, "a"), (Yours, "b"), (Theirs, "c")]);
    }
}
