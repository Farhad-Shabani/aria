//! Pooled percentiles over word occurrences, and the verdicts that compare two
//! builds.
//!
//! An occurrence is one eligible word in one trial: its latency when it
//! landed, `None` when it was missed or ambiguous. Percentiles pool every
//! occurrence across repeats, so a word that stalls in two of ten repeats moves
//! p90 instead of disappearing into a per-word median.

use aria_testkit::stats::bootstrap_unbounded;

/// A nearest-rank percentile. Misses rank after every receipt, so a rank that
/// falls on one is not reached, never a made-up deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rank {
    Reached(i64),
    NotReached,
}

/// The `percent`th percentile of `occurrences`, at rank `ceil(percent × N /
/// 100)`. `None` when there are no occurrences.
pub fn percentile(occurrences: &[Option<i64>], percent: u32) -> Option<Rank> {
    assert!(
        (1..=100).contains(&percent),
        "a percentile lies between 1 and 100"
    );
    let rank = (percent as usize * occurrences.len()).div_ceil(100);
    if rank == 0 {
        return None;
    }
    let mut landed: Vec<i64> = occurrences.iter().flatten().copied().collect();
    if rank > landed.len() {
        return Some(Rank::NotReached);
    }
    Some(Rank::Reached(*landed.select_nth_unstable(rank - 1).1))
}

/// The share of occurrences that landed, in percent. `None` when there are no
/// occurrences.
pub fn landed_percent(occurrences: &[Option<i64>]) -> Option<f64> {
    let landed = occurrences.iter().flatten().count();
    (!occurrences.is_empty()).then(|| 100.0 * landed as f64 / occurrences.len() as f64)
}

/// What a gate compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    /// A latency percentile, in the occurrences' unit.
    Percentile(u32),
    /// The share of occurrences that landed, in percentage points.
    Landed,
}

impl Metric {
    /// Higher is worse. Undefined for no occurrences or an unreached
    /// percentile.
    fn cost(self, occurrences: &[Option<i64>]) -> Option<f64> {
        match self {
            Self::Percentile(percent) => match percentile(occurrences, percent)? {
                Rank::Reached(latency) => Some(latency as f64),
                Rank::NotReached => None,
            },
            Self::Landed => landed_percent(occurrences).map(|landed| -landed),
        }
    }
}

/// Every occurrence of one entry, across all its repeats, in both builds.
/// Resampling keeps them together, so repeats of one recording never count as
/// independent evidence.
#[derive(Debug, Clone, Copy)]
pub struct PairedEntry<'a> {
    pub baseline: &'a [Option<i64>],
    pub candidate: &'a [Option<i64>],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    Inconclusive,
}

impl Verdict {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Inconclusive => "inconclusive",
        }
    }
}

/// How much worse the candidate is than the baseline on a check, in the
/// check's unit: positive is worse.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Harm {
    /// The observed harm, and where it plausibly lies at 95%, resampling
    /// entries. The range is `None` for fewer than two entries, or a check
    /// that has no resampling.
    Measured {
        observed: f64,
        interval: Option<(f64, f64)>,
    },
    /// The candidate lost a percentile the baseline reached.
    LostPercentile,
    /// A build has nothing to measure, or neither reached the percentile.
    Unmeasured,
}

impl Harm {
    /// Judges the harm against `margin`, the most harm accepted.
    ///
    /// A pass needs both the observed harm and the upper 95% bound within the
    /// margin. The bootstrap alone can miss a jump in a percentile that one
    /// extra slow word causes, because most resamples never cross it. A
    /// lower bound above the margin fails, and so does a candidate that loses
    /// a percentile the baseline reached.
    pub fn verdict(self, margin: f64) -> Verdict {
        match self {
            Self::Measured { observed, interval } => decide(observed, interval, margin),
            Self::LostPercentile => Verdict::Fail,
            Self::Unmeasured => Verdict::Inconclusive,
        }
    }
}

/// The candidate's harm on `metric`, in the metric's unit.
pub fn harm(entries: &[PairedEntry<'_>], metric: Metric) -> Harm {
    let baseline: Vec<_> = entries
        .iter()
        .flat_map(|entry| entry.baseline)
        .copied()
        .collect();
    let candidate: Vec<_> = entries
        .iter()
        .flat_map(|entry| entry.candidate)
        .copied()
        .collect();
    let baseline_cost = metric.cost(&baseline);
    let (Some(baseline_cost), Some(candidate_cost)) = (baseline_cost, metric.cost(&candidate))
    else {
        let lost_a_reached_percentile = baseline_cost.is_some()
            && matches!(metric, Metric::Percentile(percent)
                if percentile(&candidate, percent) == Some(Rank::NotReached));
        return if lost_a_reached_percentile {
            Harm::LostPercentile
        } else {
            Harm::Unmeasured
        };
    };
    Harm::Measured {
        observed: candidate_cost - baseline_cost,
        interval: harm_interval(entries, metric),
    }
}

/// Errors against reference words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub errors: usize,
    pub words: usize,
}

impl Counts {
    /// Errors per hundred reference words; `None` without reference words.
    pub fn percent(self) -> Option<f64> {
        (self.words > 0).then(|| 100.0 * self.errors as f64 / self.words as f64)
    }
}

impl std::ops::Add for Counts {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        Self {
            errors: self.errors + other.errors,
            words: self.words + other.words,
        }
    }
}

impl std::iter::Sum for Counts {
    fn sum<I: Iterator<Item = Self>>(counts: I) -> Self {
        counts.fold(Self::default(), |total, counts| total + counts)
    }
}

/// One entry's counts across its repeats, in both builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedCounts {
    pub baseline: Counts,
    pub candidate: Counts,
}

/// The candidate's extra errors, in percentage points of the pooled error
/// rate. Pooling counts before dividing keeps a short entry from weighing as
/// much as a long one.
pub fn error_rate_harm(entries: &[PairedCounts]) -> Harm {
    let harm = |draw: &[usize]| {
        let pooled = |side: fn(&PairedCounts) -> Counts| {
            draw.iter()
                .map(|&entry| side(&entries[entry]))
                .sum::<Counts>()
        };
        Some(
            pooled(|entry| entry.candidate).percent()?
                - pooled(|entry| entry.baseline).percent()?,
        )
    };
    let indices: Vec<usize> = (0..entries.len()).collect();
    match harm(&indices) {
        Some(observed) => Harm::Measured {
            observed,
            interval: bootstrap_unbounded(&indices, harm),
        },
        None => Harm::Unmeasured,
    }
}

fn decide(observed: f64, interval: Option<(f64, f64)>, margin: f64) -> Verdict {
    match interval {
        Some((lower, _)) if lower > margin => Verdict::Fail,
        Some((_, upper)) if observed <= margin && upper <= margin => Verdict::Pass,
        _ => Verdict::Inconclusive,
    }
}

/// Where the candidate's harm plausibly lies, at 95%, resampling entries.
fn harm_interval<'a>(entries: &[PairedEntry<'a>], metric: Metric) -> Option<(f64, f64)> {
    let harm = |draw: &[usize]| {
        let pooled = |side: fn(PairedEntry<'a>) -> &'a [Option<i64>]| -> Vec<Option<i64>> {
            draw.iter()
                .flat_map(|&entry| side(entries[entry]))
                .copied()
                .collect()
        };
        Some(
            metric.cost(&pooled(|entry| entry.candidate))?
                - metric.cost(&pooled(|entry| entry.baseline))?,
        )
    };
    let indices: Vec<usize> = (0..entries.len()).collect();
    bootstrap_unbounded(&indices, harm)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One entry's occurrences: baseline, then candidate.
    type Sides = (Vec<Option<i64>>, Vec<Option<i64>>);

    fn latencies(fast: usize, slow: usize) -> Vec<Option<i64>> {
        let mut occurrences = vec![Some(100); fast];
        occurrences.extend(vec![Some(2_000); slow]);
        occurrences
    }

    fn paired(sides: &[Sides]) -> Vec<PairedEntry<'_>> {
        sides
            .iter()
            .map(|(baseline, candidate)| PairedEntry {
                baseline,
                candidate,
            })
            .collect()
    }

    #[test]
    fn percentiles_pool_every_occurrence() {
        let occurrences = latencies(8, 2);
        assert_eq!(percentile(&occurrences, 50), Some(Rank::Reached(100)));
        assert_eq!(percentile(&occurrences, 90), Some(Rank::Reached(2_000)));
        assert_eq!(percentile(&[], 50), None);
    }

    #[test]
    fn a_rank_on_a_miss_is_not_reached() {
        let mut two_misses = vec![Some(100); 8];
        two_misses.extend([None, None]);
        assert_eq!(percentile(&two_misses, 90), Some(Rank::NotReached));
        assert_eq!(landed_percent(&two_misses), Some(80.0));

        let mut one_miss: Vec<_> = (1..=9).map(|step| Some(step * 100)).collect();
        one_miss.push(None);
        assert_eq!(percentile(&one_miss, 90), Some(Rank::Reached(900)));
    }

    #[test]
    fn one_extra_stall_that_moves_p90_blocks_a_pass() {
        let slow_counts = [1, 65, 66, 68, 72, 80, 96];
        let sides: Vec<_> = slow_counts
            .iter()
            .enumerate()
            .map(|(entry, &slow)| {
                let extra = usize::from(entry == 0);
                (
                    latencies(640 - slow, slow),
                    latencies(640 - slow - extra, slow + extra),
                )
            })
            .collect();
        let entries = paired(&sides);
        let metric = Metric::Percentile(90);
        let baseline: Vec<_> = entries
            .iter()
            .flat_map(|entry| entry.baseline)
            .copied()
            .collect();
        let candidate: Vec<_> = entries
            .iter()
            .flat_map(|entry| entry.candidate)
            .copied()
            .collect();

        assert_eq!(percentile(&baseline, 90), Some(Rank::Reached(100)));
        assert_eq!(percentile(&candidate, 90), Some(Rank::Reached(2_000)));
        assert_eq!(harm_interval(&entries, metric), Some((0.0, 0.0)));
        assert_eq!(harm(&entries, metric).verdict(0.0), Verdict::Inconclusive);
    }

    #[test]
    fn losing_a_reached_percentile_fails() {
        let mut missing = vec![Some(100); 8];
        missing.extend([None, None]);
        let regressed = [
            (vec![Some(100); 10], missing.clone()),
            (vec![Some(100); 10], missing.clone()),
        ];
        assert_eq!(
            harm(&paired(&regressed), Metric::Percentile(90)).verdict(1_000.0),
            Verdict::Fail
        );
        let neither = [
            (missing.clone(), missing.clone()),
            (missing.clone(), missing),
        ];
        assert_eq!(
            harm(&paired(&neither), Metric::Percentile(90)).verdict(1_000.0),
            Verdict::Inconclusive
        );
    }

    #[test]
    fn a_steady_difference_passes_or_fails_against_the_margin() {
        let slower = [
            (vec![Some(100); 10], vec![Some(150); 10]),
            (vec![Some(200); 10], vec![Some(250); 10]),
        ];
        assert_eq!(
            harm(&paired(&slower), Metric::Percentile(50)).verdict(10.0),
            Verdict::Fail
        );
        assert_eq!(
            harm(&paired(&slower), Metric::Percentile(50)).verdict(60.0),
            Verdict::Pass
        );

        let fewer_landed = [
            (
                vec![Some(100); 10],
                latencies(9, 0).into_iter().chain([None]).collect(),
            ),
            (
                vec![Some(100); 10],
                latencies(9, 0).into_iter().chain([None]).collect(),
            ),
        ];
        assert_eq!(
            harm(&paired(&fewer_landed), Metric::Landed).verdict(5.0),
            Verdict::Fail
        );
        assert_eq!(
            harm(&paired(&fewer_landed), Metric::Landed).verdict(10.0),
            Verdict::Pass
        );
    }

    #[test]
    fn one_entry_cannot_pass() {
        let single = [(vec![Some(100); 10], vec![Some(100); 10])];
        assert_eq!(
            harm(&paired(&single), Metric::Percentile(50)).verdict(0.0),
            Verdict::Inconclusive
        );
    }
}
