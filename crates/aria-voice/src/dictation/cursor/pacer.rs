//! When streamed letters fall due, so a segment types as a steady flow
//! rather than in one burst.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The shortest wait between two paced posts.
pub(super) const POST_INTERVAL: Duration = Duration::from_millis(25);
/// The longest any letter waits after its segment arrives.
const MAX_LAG: Duration = Duration::from_millis(300);
/// The longest the backlog takes to type once the press ends.
const FINISH_DRAIN: Duration = Duration::from_millis(120);
/// The gap assumed before two segments arrived: about the median between
/// streamed segments.
const FIRST_GAP: Duration = Duration::from_millis(500);
/// The share of the gap a segment's letters take. Less than all of it, so
/// text keeps close to the voice and the flow pauses briefly instead.
const SPREAD_SHARE: f64 = 0.25;
/// A gap between segments is counted at least this long. Longer gaps than
/// [`LONGEST_GAP`] are pauses in speech, not its rhythm, and are not counted.
const SHORTEST_GAP: Duration = Duration::from_millis(250);
const LONGEST_GAP: Duration = Duration::from_millis(1000);
/// How much the newest gap moves the average.
const NEWEST_GAP_WEIGHT: f64 = 0.3;

/// What a paced post may type now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    Nothing,
    /// This many letters, with more still to come.
    Letters(usize),
    /// Every letter left, however many the post finds.
    All,
}

/// Counts letters, never text. A letter is one grapheme cluster.
///
/// Each push spreads the whole untyped backlog over the spread, a share of
/// the average gap between segments, so letters flow at one rate until the
/// next segment arrives. [`MAX_LAG`] bounds every letter's wait, and posts
/// stay [`POST_INTERVAL`] apart.
#[derive(Debug)]
pub(super) struct Pacer {
    /// The average gap between segments.
    gap: Duration,
    last_push: Option<Instant>,
    last_post: Option<Instant>,
    pushed: usize,
    typed: usize,
    /// Letters due at `since`, rising at `rate` per second.
    from: usize,
    since: Instant,
    rate: f64,
    /// Each push's last letter and when it falls due at the latest, oldest
    /// first.
    deadlines: VecDeque<(usize, Instant)>,
}

impl Pacer {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            gap: FIRST_GAP,
            last_push: None,
            last_post: None,
            pushed: 0,
            typed: 0,
            from: 0,
            since: now,
            rate: 0.0,
            deadlines: VecDeque::new(),
        }
    }

    /// `letters` more arrived.
    pub(super) fn push(&mut self, letters: usize, now: Instant) {
        if letters == 0 {
            return;
        }
        let due = self.due_total(now);
        if let Some(last) = self.last_push {
            let gap = now.saturating_duration_since(last);
            if gap <= LONGEST_GAP {
                let gap = gap.max(SHORTEST_GAP).as_secs_f64();
                let average = self.gap.as_secs_f64();
                self.gap = Duration::from_secs_f64(average + (gap - average) * NEWEST_GAP_WEIGHT);
            }
        }
        self.last_push = Some(now);
        self.pushed += letters;
        self.deadlines.push_back((self.pushed, now + MAX_LAG));
        self.restart(due, now, self.spread());
    }

    /// `letters` of a closing mark arrived. Keeps the current typing rate
    /// instead of treating the mark as a new speech segment.
    pub(super) fn push_mark(&mut self, letters: usize, now: Instant) {
        if letters == 0 {
            return;
        }
        let due = self.due_total(now);
        self.pushed += letters;
        self.deadlines.push_back((self.pushed, now + MAX_LAG));
        let min_rate = (self.pushed - due) as f64 / self.spread().as_secs_f64();
        self.from = due;
        self.since = now;
        self.rate = self.rate.max(min_rate);
    }

    pub(super) fn is_caught_up(&self) -> bool {
        self.typed >= self.pushed
    }

    pub(super) fn due(&self, now: Instant) -> Due {
        if self.typed >= self.pushed || now < self.next_post(now) {
            return Due::Nothing;
        }
        match self.due_total(now) {
            total if total >= self.pushed => Due::All,
            total if total > self.typed => Due::Letters(total - self.typed),
            _ => Due::Nothing,
        }
    }

    /// When [`Self::due`] next has at least `min_letters` (or every letter
    /// left), or `None` once all pushed letters are typed.
    pub(super) fn next_due(&self, min_letters: usize, now: Instant) -> Option<Instant> {
        if self.typed >= self.pushed {
            return None;
        }
        let target = (self.typed + min_letters.max(1)).min(self.pushed);
        let due = self.due_total(now);
        let next = if due >= target {
            now
        } else {
            let ramp = (self.rate > 0.0).then(|| {
                let wait = (target - self.from) as f64 / self.rate;
                self.since + ceil_duration(wait)
            });
            let deadline = self
                .deadlines
                .iter()
                .find(|&&(last, _)| last >= target)
                .map(|&(_, at)| at);
            match (ramp, deadline) {
                (Some(ramp), Some(deadline)) => ramp.min(deadline),
                (ramp, deadline) => ramp.or(deadline)?,
            }
        };
        Some(next.max(self.next_post(now)))
    }

    /// A post at `now` typed `letters`.
    pub(super) fn mark_typed(&mut self, letters: usize, now: Instant) {
        self.last_post = Some(now);
        self.typed = (self.typed + letters).min(self.pushed);
        while self
            .deadlines
            .front()
            .is_some_and(|&(last, _)| last <= self.typed)
        {
            self.deadlines.pop_front();
        }
    }

    /// Everything pushed went out some other way.
    pub(super) fn mark_all_typed(&mut self) {
        self.typed = self.pushed;
        self.deadlines.clear();
    }

    /// Types the rest within [`FINISH_DRAIN`], or sooner at the current rate.
    pub(super) fn hurry(&mut self, now: Instant) {
        let due = self.due_total(now);
        let over = self.spread().min(FINISH_DRAIN);
        let min_rate = (self.pushed - due) as f64 / over.as_secs_f64();
        self.from = due;
        self.since = now;
        self.rate = self.rate.max(min_rate);
    }

    /// How long the backlog takes to type from a push.
    fn spread(&self) -> Duration {
        self.gap.mul_f64(SPREAD_SHARE)
    }

    pub(super) fn next_post(&self, now: Instant) -> Instant {
        self.last_post.map_or(now, |posted| posted + POST_INTERVAL)
    }

    fn restart(&mut self, due: usize, now: Instant, over: Duration) {
        self.from = due;
        self.since = now;
        self.rate = (self.pushed - due) as f64 / over.as_secs_f64();
    }

    /// Letters due by `now`, typed ones included.
    fn due_total(&self, now: Instant) -> usize {
        let elapsed = now.saturating_duration_since(self.since).as_secs_f64();
        // The epsilon keeps a letter due at the instant `next_due` names for it.
        let eps = (self.rate * 1e-9).max(1e-6);
        let ramp = self.from + (self.rate * elapsed + eps) as usize;
        let forced = self
            .deadlines
            .iter()
            .take_while(|&&(_, at)| at <= now)
            .map(|&(last, _)| last)
            .last()
            .unwrap_or(0);
        ramp.max(forced).max(self.typed).min(self.pushed)
    }
}

fn ceil_duration(seconds: f64) -> Duration {
    let nanos = (seconds * 1e9).ceil();
    if nanos.is_finite() && nanos >= 0.0 && nanos <= u64::MAX as f64 {
        Duration::from_nanos(nanos as u64)
    } else {
        Duration::from_secs_f64(seconds.max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn a_segment_types_across_one_spread() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        let spread = pacer.spread();
        pacer.push(30, start);

        assert_eq!(pacer.due(start), Due::Nothing);
        assert_eq!(pacer.due(start + spread / 2), Due::Letters(15));
        assert_eq!(pacer.due(start + spread), Due::All);
        assert_eq!(pacer.next_due(1, start + spread), Some(start + spread));
    }

    #[test]
    fn typed_letters_are_no_longer_due() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        let spread = pacer.spread();
        pacer.push(30, start);
        pacer.mark_typed(10, start);

        assert_eq!(pacer.due(start + spread / 2), Due::Letters(5));
        pacer.mark_all_typed();
        assert_eq!(pacer.due(start + spread), Due::Nothing);
        assert_eq!(pacer.next_due(1, start + spread), None);
    }

    #[test]
    fn posts_stay_a_post_interval_apart() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(100, start);
        let posted = start + pacer.spread() / 2;
        pacer.mark_typed(1, posted);

        assert_eq!(pacer.due(posted + POST_INTERVAL - ms(1)), Due::Nothing);
        assert!(matches!(pacer.due(posted + POST_INTERVAL), Due::Letters(_)));
        assert!(pacer.next_due(1, posted).unwrap() >= posted + POST_INTERVAL);
    }

    #[test]
    fn a_segment_mid_spread_spreads_the_whole_backlog_again() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(30, start);
        let pushed = start + ms(100);
        let before = pacer.due_total(pushed);
        pacer.push(30, pushed);

        let mut last = before;
        for step in 0..=60 {
            let due = pacer.due_total(pushed + ms(step * 10));
            assert!(due >= last, "due went back from {last} to {due}");
            last = due;
        }
        assert_eq!(last, 60);
        // Faster than the first segment alone, never stalled.
        assert!(pacer.due_total(pushed + ms(50)) > before + 5);
    }

    #[test]
    fn no_letter_waits_past_the_longest_lag() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        // Gaps past the longest count as pauses, so this gap stays long.
        pacer.gap = ms(60_000);
        pacer.push(100, start);

        assert!(matches!(
            pacer.due(start + MAX_LAG - ms(1)),
            Due::Letters(_)
        ));
        assert_eq!(pacer.due(start + MAX_LAG), Due::All);
        assert!(pacer.next_due(1, start).unwrap() <= start + MAX_LAG);
    }

    #[test]
    fn the_spread_follows_the_gaps_between_segments() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        let mut at = start;
        for _ in 0..30 {
            pacer.push(1, at);
            at += ms(700);
        }
        assert!((pacer.gap.as_millis() as i64 - 700).abs() <= 5);
        assert!((pacer.spread().as_millis() as i64 - (700.0 * SPREAD_SHARE) as i64).abs() <= 5);

        for _ in 0..30 {
            pacer.push(1, at);
            at += ms(50);
        }
        assert!((pacer.gap.as_millis() as i64 - SHORTEST_GAP.as_millis() as i64).abs() <= 5);

        let before = pacer.gap;
        pacer.push(1, at + ms(5_000));
        assert_eq!(pacer.gap, before, "a pause is no gap in the rhythm");
    }

    #[test]
    fn the_next_letter_falls_due_when_the_ramp_reaches_it() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(6, start);

        let next = pacer.next_due(1, start).unwrap();
        assert_eq!(pacer.due(next), Due::Letters(1));
        assert_eq!(pacer.due(next - ms(1)), Due::Nothing);
    }

    #[test]
    fn hurrying_types_the_rest_within_the_finish_drain() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(100, start);
        let stop = start + ms(50);
        pacer.hurry(stop);

        assert_eq!(pacer.due(stop + FINISH_DRAIN), Due::All);
        assert!(matches!(pacer.due(stop + ms(50)), Due::Letters(_)));
    }

    #[test]
    fn hurrying_never_slows_down_a_faster_tail() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(20, start);
        let near_end = start + pacer.spread() - ms(10);
        pacer.mark_typed(19, near_end - POST_INTERVAL);
        pacer.hurry(near_end);

        let next = pacer.next_due(1, near_end).unwrap();
        assert!(
            next <= near_end + ms(15),
            "tail slowed to {:?}",
            next - near_end
        );
        assert_eq!(pacer.due(next), Due::All);
    }

    #[test]
    fn a_closing_mark_keeps_the_current_rate_and_gap() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(20, start);
        let gap = pacer.gap;
        let done = start + pacer.spread();
        pacer.mark_typed(20, done - POST_INTERVAL);

        pacer.push_mark(1, done);
        pacer.hurry(done);

        assert_eq!(pacer.gap, gap);
        let next = pacer.next_due(1, done).unwrap();
        assert!(
            next <= done + ms(15),
            "closing mark stalled for {:?}",
            next - done
        );
        assert_eq!(pacer.due(next), Due::All);
    }

    #[test]
    fn already_due_letters_wake_immediately() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(20, start);
        let mid = start + ms(50);

        assert_eq!(pacer.next_due(1, mid), Some(mid));
        assert!(pacer.next_due(10, mid).unwrap() > mid);
    }

    #[test]
    fn high_rate_next_due_still_makes_the_target_due() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(10_000, start);
        let next = pacer.next_due(1, start).unwrap();
        assert!(matches!(pacer.due(next), Due::Letters(_) | Due::All));
    }
}
