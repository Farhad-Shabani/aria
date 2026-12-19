//! When streamed letters fall due, so a segment types as a steady flow
//! rather than in one burst.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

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
const SPREAD_SHARE: f64 = 0.40;
/// A gap between segments is counted at least this long. Longer gaps than
/// [`LONGEST_GAP`] are pauses in speech, not its rhythm, and are not counted.
const SHORTEST_GAP: Duration = Duration::from_millis(250);
const LONGEST_GAP: Duration = Duration::from_millis(1000);
const NEWEST_GAP_WEIGHT: f64 = 0.3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    Nothing,
    Letters(usize),
    All,
}

/// Counts letters, never text. A letter is one grapheme cluster.
///
/// Each push spreads the not-yet-due letters over a share of the average
/// gap between segments. [`MAX_LAG`] bounds every letter's wait, and posts
/// stay [`POST_INTERVAL`] apart.
#[derive(Debug)]
pub(super) struct Pacer {
    gap: Duration,
    last_push: Option<Instant>,
    last_post: Option<Instant>,
    pushed: usize,
    typed: usize,
    /// Letters due at `since`, rising at `rate` per second.
    from: f64,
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
            from: 0.0,
            since: now,
            rate: 0.0,
            deadlines: VecDeque::new(),
        }
    }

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
        self.append(letters, now);
        self.from = due as f64;
        self.since = now;
        self.rate = (self.pushed - due) as f64 / self.spread().as_secs_f64();
    }

    /// Keeps the current rate as a floor and leaves the segment gap untouched.
    pub(super) fn push_mark(&mut self, letters: usize, now: Instant) {
        if letters == 0 {
            return;
        }
        let tail_due = self.due_total(now) == self.pushed;
        self.append(letters, now);
        if tail_due {
            // Waiting for punctuation would delay the final post.
            self.from = self.pushed as f64;
            self.since = now;
        } else {
            self.accelerate(now, self.spread());
        }
    }

    fn append(&mut self, letters: usize, now: Instant) {
        self.pushed += letters;
        self.deadlines.push_back((self.pushed, now + MAX_LAG));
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
                let wait = (target as f64 - self.from) / self.rate;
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

    pub(super) fn mark_all_typed(&mut self) {
        self.typed = self.pushed;
        self.deadlines.clear();
    }

    /// Raises the rate so remaining letters fall due within [`FINISH_DRAIN`].
    pub(super) fn hurry(&mut self, now: Instant) {
        // The last letter may fall due just after a post, so reserve a full interval.
        self.accelerate(now, self.spread().min(FINISH_DRAIN - POST_INTERVAL));
    }

    fn accelerate(&mut self, now: Instant, over: Duration) {
        let progress = self.ramp(now);
        let rate = (self.pushed as f64 - progress) / over.as_secs_f64();
        if rate > self.rate {
            self.from = progress;
            self.since = now;
            self.rate = rate;
        }
    }

    fn spread(&self) -> Duration {
        self.gap.mul_f64(SPREAD_SHARE).min(MAX_LAG)
    }

    pub(super) fn next_post(&self, now: Instant) -> Instant {
        self.last_post.map_or(now, |posted| posted + POST_INTERVAL)
    }

    fn ramp(&self, now: Instant) -> f64 {
        self.from + self.rate * now.saturating_duration_since(self.since).as_secs_f64()
    }

    /// Letters due by `now`, typed ones included.
    fn due_total(&self, now: Instant) -> usize {
        // The epsilon keeps a letter due at the instant `next_due` names for it.
        let eps = (self.rate * 1e-9).max(1e-6);
        let ramp = (self.ramp(now) + eps) as usize;
        let mut total = ramp.max(self.typed).min(self.pushed);
        // Once a post is due, it must take letters that cannot wait for the next slot.
        for &(last, deadline) in &self.deadlines {
            if deadline > now && (total == self.typed || deadline >= now + POST_INTERVAL) {
                break;
            }
            total = total.max(last);
        }
        total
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

    fn slow_speech() -> (Pacer, Instant) {
        let mut now = Instant::now();
        let mut pacer = Pacer::new(now);
        for _ in 0..50 {
            pacer.push(1, now);
            pacer.mark_all_typed();
            now += ms(1_000);
        }
        (pacer, now)
    }

    fn type_until(pacer: &mut Pacer, mut now: Instant, end: Instant) {
        while let Some(next) = pacer.next_due(1, now) {
            if next > end {
                break;
            }
            if let Some(last) = pacer.last_post {
                assert!(next >= last + POST_INTERVAL);
            }
            let letters = match pacer.due(next) {
                Due::Nothing => panic!("woke without a letter due"),
                Due::Letters(count) => count,
                Due::All => pacer.pushed - pacer.typed,
            };
            pacer.mark_typed(letters, next);
            now = next;
        }
    }

    #[test]
    fn spaced_posts_finish_by_the_segment_deadline() {
        let (mut pacer, start) = slow_speech();
        pacer.push(20, start);
        type_until(&mut pacer, start, start + MAX_LAG);
        assert!(pacer.is_caught_up());
    }

    #[test]
    fn spaced_posts_finish_by_the_stop_deadline() {
        let (mut pacer, start) = slow_speech();
        pacer.push(20, start);
        pacer.hurry(start);
        type_until(&mut pacer, start, start + FINISH_DRAIN);
        assert!(pacer.is_caught_up());
    }

    #[test]
    fn a_new_segment_and_stop_keep_the_older_deadline() {
        let (mut pacer, start) = slow_speech();
        pacer.push(100, start);
        let first = pacer.pushed;
        let second = start + ms(151);
        type_until(&mut pacer, start, second);
        pacer.push(1, second);
        let stop = start + ms(190);
        type_until(&mut pacer, second, stop);
        pacer.hurry(stop);

        type_until(&mut pacer, stop, start + MAX_LAG);
        assert!(pacer.typed >= first);
        type_until(&mut pacer, start + MAX_LAG, stop + FINISH_DRAIN);
        assert!(pacer.is_caught_up());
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
    fn slow_speech_spreads_letters_evenly_up_to_the_lag_limit() {
        let (mut pacer, start) = slow_speech();
        pacer.push(100, start);

        assert_eq!(pacer.due(start + MAX_LAG / 2), Due::Letters(50));
        assert!(matches!(
            pacer.due(start + MAX_LAG - POST_INTERVAL),
            Due::Letters(_)
        ));
        assert_eq!(pacer.due(start + MAX_LAG - ms(1)), Due::All);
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
    fn a_short_first_word_types_one_letter_per_post() {
        let start = Instant::now();
        let mut pacer = Pacer::new(start);
        pacer.push(8, start);

        let mut now = start;
        for _ in 0..7 {
            now = pacer.next_due(1, now).unwrap();
            assert_eq!(pacer.due(now - ms(1)), Due::Nothing);
            assert_eq!(pacer.due(now), Due::Letters(1));
            pacer.mark_typed(1, now);
        }
        assert_eq!(pacer.next_due(1, now), Some(start + ms(200)));
        assert_eq!(pacer.due(start + ms(200)), Due::All);
    }

    fn pacing(letters: usize, start: Instant) -> Pacer {
        let mut pacer = Pacer::new(start);
        pacer.push(letters, start);
        pacer
    }

    #[test]
    fn hurrying_keeps_progress_toward_the_next_letter() {
        let start = Instant::now();
        for posted in [0, 3] {
            let mut pacer = pacing(4, start);
            let interval = pacer.spread() / 4;
            for at in 1..=posted {
                pacer.mark_typed(1, start + interval * at);
            }
            let scheduled = start + interval * (posted + 1);
            let stop = scheduled - ms(5);
            pacer.hurry(stop);
            let next = pacer.next_due(1, stop).unwrap();
            assert!(next <= scheduled);
            assert_ne!(pacer.due(next), Due::Nothing);
        }
    }

    #[test]
    fn a_closing_mark_keeps_the_tail_on_schedule_and_posts_spaced() {
        let start = Instant::now();
        let mut pacer = pacing(10, start);
        let end = start + pacer.spread();
        pacer.mark_typed(8, end - POST_INTERVAL);
        let stop = end - ms(5);
        let scheduled = pacer.next_due(1, stop).unwrap();
        pacer.push_mark(1, stop);
        pacer.hurry(stop);
        let next = pacer.next_due(1, stop).unwrap();
        assert_eq!(next, scheduled);
        assert_eq!(pacer.due(next), Due::Letters(2));
        pacer.mark_typed(2, next);
        let mark = pacer.next_due(1, next).unwrap();
        assert_eq!(mark, next + POST_INTERVAL);
        assert_eq!(pacer.due(mark), Due::All);
    }

    #[test]
    fn a_closing_mark_joins_an_already_due_final_post() {
        let start = Instant::now();
        let mut pacer = pacing(4, start);
        let stop = start + pacer.spread();
        pacer.push_mark(1, stop);
        pacer.hurry(stop);
        assert_eq!(pacer.next_due(1, stop), Some(stop));
        assert_eq!(pacer.due(stop), Due::All);
    }

    #[test]
    fn hurrying_fits_spaced_posts_within_the_finish_drain() {
        let start = Instant::now();
        for letters in [7, 1_500] {
            let mut pacer = pacing(letters, start);
            pacer.hurry(start);
            let mut now = start;
            let mut left = letters;
            while let Some(next) = pacer.next_due(1, now) {
                if left != letters {
                    assert!(next >= now + POST_INTERVAL);
                }
                let posted = match pacer.due(next) {
                    Due::Nothing => panic!("woke before a letter was due"),
                    Due::Letters(count) => count,
                    Due::All => left,
                };
                pacer.mark_typed(posted, next);
                left -= posted;
                now = next;
            }
            assert_eq!(left, 0);
            assert!(now <= start + FINISH_DRAIN);
        }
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
