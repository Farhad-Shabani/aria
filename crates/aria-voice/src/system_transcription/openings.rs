//! When a session may take in the microphone.

use std::time::Duration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Microphone {
    #[default]
    Closed,
    /// It hears, and its audio waits in memory until this becomes [`Self::Open`],
    /// which keeps it, or [`Self::Closed`], which drops it.
    Held,
    /// It hears nothing for now. What waits goes on waiting.
    Paused,
    Open,
    /// [`Self::Open`], but of what waits, only the last part is kept, this long.
    OpenSince(Duration),
}

/// Oldest first, so only the last one can still be open.
#[derive(Clone, Debug, Default)]
pub(super) struct Openings(Vec<Opening>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Opening {
    from: Duration,
    /// `None` while it lasts.
    to: Option<Duration>,
    is_held: bool,
}

impl Openings {
    pub(super) fn turn(&mut self, now: Duration, microphone: Microphone) {
        match microphone {
            Microphone::Open => {
                for opening in &mut self.0 {
                    opening.is_held = false;
                }
                if !self.is_open() {
                    self.open(now, false);
                }
            }
            Microphone::OpenSince(ago) => {
                let since = now.saturating_sub(ago);
                self.0
                    .retain(|it| !it.is_held || it.to.is_none_or(|to| to > since));
                for held in self.0.iter_mut().filter(|it| it.is_held) {
                    held.from = held.from.max(since);
                }
                self.turn(now, Microphone::Open);
            }
            Microphone::Held => {
                if !self.last_open().is_some_and(|last| last.is_held) {
                    self.close(now);
                    self.open(now, true);
                }
            }
            Microphone::Paused => self.close(now),
            Microphone::Closed => {
                self.0.retain(|opening| !opening.is_held);
                self.close(now);
            }
        }
    }

    fn open(&mut self, from: Duration, is_held: bool) {
        self.0.push(Opening {
            from,
            to: None,
            is_held,
        });
    }

    fn close(&mut self, now: Duration) {
        if let Some(last) = self.last_open() {
            last.to = Some(now);
        }
    }

    fn last_open(&mut self) -> Option<&mut Opening> {
        self.0.last_mut().filter(|opening| opening.to.is_none())
    }

    /// Whether it is open or held now.
    pub(super) fn is_open(&self) -> bool {
        self.0.last().is_some_and(|opening| opening.to.is_none())
    }

    /// Before this time, it is decided what may be kept. That is `now` while
    /// nothing is held.
    pub(super) fn decided_to(&self, now: Duration) -> Duration {
        self.0
            .iter()
            .find(|opening| opening.is_held)
            .map_or(now, |opening| opening.from)
    }

    /// The parts of `span` that may be kept. What is only held is left out.
    pub(super) fn open_in(
        &self,
        span: (Duration, Duration),
    ) -> impl Iterator<Item = (Duration, Duration)> + '_ {
        let (from, to) = span;
        self.0
            .iter()
            .filter(|opening| !opening.is_held)
            .map(move |opening| {
                let end = opening.to.map_or(to, |end| end.min(to));
                (opening.from.max(from), end)
            })
            .filter(|(from, to)| from < to)
    }

    pub(super) fn forget_before(&mut self, at: Duration) {
        self.0.retain(|opening| opening.to.is_none_or(|to| to > at));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Microphone::{Closed, Held, Open, OpenSince, Paused};

    fn at(second: u64) -> Duration {
        Duration::from_secs(second)
    }

    fn open(turns: &[(u64, Microphone)]) -> Vec<(u64, u64)> {
        let mut openings = Openings::default();
        for &(second, microphone) in turns {
            openings.turn(at(second), microphone);
        }
        openings
            .open_in((at(0), at(100)))
            .map(|(from, to)| (from.as_secs(), to.as_secs()))
            .collect()
    }

    #[test]
    fn what_was_held_is_kept_only_if_it_opens() {
        assert_eq!(open(&[(1, Held), (5, Open), (9, Closed)]), [(1, 9)]);
        assert_eq!(open(&[(1, Held), (5, Closed), (7, Open)]), [(7, 100)]);
        assert_eq!(
            open(&[(1, Open), (5, Held), (7, Closed)]),
            [(1, 5)],
            "a call that didn't come back"
        );
        assert_eq!(
            open(&[(1, Open), (5, Held), (7, Open)]),
            [(1, 5), (5, 100)],
            "a call that did"
        );
        assert_eq!(open(&[(1, Held)]), []);
    }

    #[test]
    fn what_was_held_before_the_call_began_is_dropped() {
        let since = |at| OpenSince(Duration::from_secs(at));
        assert_eq!(
            open(&[(1, Held), (9, since(5)), (12, since(8))]),
            [(4, 100)]
        );
        assert_eq!(open(&[(4, Held), (9, since(8))]), [(4, 100)]);
        let paused = [(1, Held), (3, Paused), (5, Held), (9, since(5))];
        assert_eq!(open(&paused), [(5, 100)]);
        let earlier = [(1, Open), (3, Closed), (5, Held), (9, since(2))];
        assert_eq!(open(&earlier), [(1, 3), (7, 100)], "what was open stays");
    }

    #[test]
    fn a_pause_keeps_what_waits_waiting() {
        let paused = [(1, Held), (5, Paused), (8, Held)];
        assert_eq!(open(&paused), []);
        let turned = |last| open(&[&paused[..], &[last]].concat());
        assert_eq!(turned((9, Open)), [(1, 5), (8, 100)]);
        assert_eq!(turned((9, Closed)), []);
        assert_eq!(
            open(&[(1, Open), (5, Paused), (8, Open)]),
            [(1, 5), (8, 100)]
        );
    }

    #[test]
    fn nothing_held_is_decided() {
        let mut openings = Openings::default();
        openings.turn(at(1), Open);
        assert_eq!(openings.decided_to(at(4)), at(4));
        openings.turn(at(5), Held);
        openings.turn(at(6), Paused);
        openings.turn(at(7), Held);
        assert_eq!(openings.decided_to(at(8)), at(5));
    }
}
