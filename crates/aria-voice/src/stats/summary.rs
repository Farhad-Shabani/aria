use std::collections::BTreeMap;
use std::time::Duration;

use time::{Date, Duration as Span};

use super::{StatsError, Usage};

const WEEK_DAYS: i64 = 7;
/// Allow a full grid for any first day of the week.
const GRID_DAYS: i64 = 53 * WEEK_DAYS;
/// Typing at 50 words per minute.
const TYPING_MS_PER_WORD: u128 = 1_200;
const LEAST_TIME_SAVED_MS: u128 = 60_000;
/// A single short recording can skew both speed and time saved.
const LEAST_WORDS_TO_JUDGE: u64 = 100;
const MS_PER_MINUTE: u128 = 60_000;
const BOOK_WORDS: u128 = 80_000;
const FIRST_MILESTONES: [u64; 3] = [1_000, 10_000, 50_000];
const MILESTONE_STEP: u64 = 100_000;
const COMPARED_WEEKS: i64 = 4;
const LEAST_STREAK: u32 = 3;

/// An absent estimate can mean there's too little data, not that the value is zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatsSummary {
    pub today: Date,
    pub dictation: Option<DictationSummary>,
    pub transcribed: Option<Duration>,
    pub asks: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationSummary {
    pub words: u64,
    pub words_last_7_days: Option<u64>,
    pub time_saved: Option<Duration>,
    pub words_per_minute: Option<u32>,
    pub active_days: Option<u32>,
    pub headline: Option<StatsHeadline>,
    pub book: Option<BookShare>,
    /// Days with words in the grid's range, oldest first.
    pub days: Vec<DayWords>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DayWords {
    pub date: Date,
    pub words: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsHeadline {
    Milestone {
        words: u64,
    },
    /// `since` ends the most recent earlier week with at least as many words.
    /// `None` means no earlier week matched this one.
    BestWeek {
        since: Option<Date>,
    },
    Streak {
        days: u32,
    },
}

/// All dictated words as a fraction or multiple of a book.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookShare {
    /// Hundredths, rounded down, below one book.
    Percent(u32),
    /// Tenths, to the nearest one, from one book up.
    Tenths(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DayUsage {
    pub(super) date: Date,
    pub(super) usage: Usage,
}

impl StatsSummary {
    /// `days` are in order, each date once.
    pub(super) fn from_days(days: &[DayUsage], today: Date) -> Result<Option<Self>, StatsError> {
        let total = days
            .iter()
            .try_fold(Usage::default(), |sum, day| sum.checked_add(day.usage))?;
        if total == Usage::default() {
            return Ok(None);
        }
        Ok(Some(Self {
            today,
            dictation: (total.words > 0)
                .then(|| DictationSummary::from_days(days, total, today))
                .transpose()?,
            transcribed: positive(total.transcribed_ms).map(Duration::from_millis),
            asks: positive(total.asks),
        }))
    }
}

impl DictationSummary {
    fn from_days(days: &[DayUsage], total: Usage, today: Date) -> Result<Self, StatsError> {
        // After a clock change, future dates still count toward all-time figures
        // but not toward calendar periods or streaks.
        let days: Vec<DayWords> = days
            .iter()
            .filter(|day| day.date <= today && day.usage.words > 0)
            .map(|day| DayWords {
                date: day.date,
                words: day.usage.words,
            })
            .collect();
        let this_week = days
            .iter()
            .filter(|day| days_before(today, day.date) < WEEK_DAYS)
            .map(|day| day.words)
            .sum();
        let active_days = days
            .iter()
            .filter(|day| (day.date.year(), day.date.month()) == (today.year(), today.month()))
            .count();
        Ok(Self {
            words: total.words,
            words_last_7_days: positive(this_week),
            time_saved: time_saved(total)?,
            words_per_minute: words_per_minute(total)?,
            active_days: positive(narrow(active_days)?),
            headline: headline(&days, this_week, today),
            book: Some(book_share(total.words)?),
            days: days
                .into_iter()
                .filter(|day| days_before(today, day.date) < GRID_DAYS)
                .collect(),
        })
    }
}

fn time_saved(total: Usage) -> Result<Option<Duration>, StatsError> {
    let saved = (TYPING_MS_PER_WORD * u128::from(total.words))
        .saturating_sub(u128::from(total.recorded_ms));
    if total.words < LEAST_WORDS_TO_JUDGE || saved < LEAST_TIME_SAVED_MS {
        return Ok(None);
    }
    Ok(Some(Duration::from_millis(narrow(saved)?)))
}

fn words_per_minute(total: Usage) -> Result<Option<u32>, StatsError> {
    if total.words < LEAST_WORDS_TO_JUDGE || total.recorded_ms == 0 {
        return Ok(None);
    }
    let speed = to_nearest(
        MS_PER_MINUTE * u128::from(total.words),
        u128::from(total.recorded_ms),
    );
    Ok(positive(narrow(speed)?))
}

fn headline(days: &[DayWords], this_week: u64, today: Date) -> Option<StatsHeadline> {
    let through_today: u64 = days.iter().map(|day| day.words).sum();
    if let Some(words) = milestone(through_today - this_week, through_today) {
        return Some(StatsHeadline::Milestone { words });
    }
    if let Some(headline) = best_week(days, this_week, today) {
        return Some(headline);
    }
    let days = streak(days, today);
    (days >= LEAST_STREAK).then_some(StatsHeadline::Streak { days })
}

fn book_share(words: u64) -> Result<BookShare, StatsError> {
    let words = u128::from(words);
    Ok(if words < BOOK_WORDS {
        BookShare::Percent(narrow(100 * words / BOOK_WORDS)?)
    } else {
        BookShare::Tenths(narrow(to_nearest(10 * words, BOOK_WORDS))?)
    })
}

fn milestone(before: u64, through_today: u64) -> Option<u64> {
    let highest = if through_today >= MILESTONE_STEP {
        through_today - through_today % MILESTONE_STEP
    } else {
        FIRST_MILESTONES
            .into_iter()
            .rfind(|&words| words <= through_today)?
    };
    (highest > before).then_some(highest)
}

/// Count full weeks back from today. A partial first week can still beat this one.
fn best_week(days: &[DayWords], this_week: u64, today: Date) -> Option<StatsHeadline> {
    let first = days_before(today, days.first()?.date);
    if this_week == 0 || (first + 1) / WEEK_DAYS <= COMPARED_WEEKS {
        return None;
    }
    let mut weeks: BTreeMap<i64, u64> = BTreeMap::new();
    for day in days {
        *weeks
            .entry(days_before(today, day.date) / WEEK_DAYS)
            .or_default() += day.words;
    }
    let nearest = weeks
        .into_iter()
        .find(|&(weeks_ago, words)| weeks_ago > 0 && words >= this_week)
        .map(|(weeks_ago, _)| weeks_ago);
    match nearest {
        Some(weeks_ago) if weeks_ago <= COMPARED_WEEKS => None,
        since => Some(StatsHeadline::BestWeek {
            since: since.map(|weeks_ago| today - Span::days(weeks_ago * WEEK_DAYS)),
        }),
    }
}

/// Days in a row with words, ending today or yesterday.
fn streak(days: &[DayWords], today: Date) -> u32 {
    let mut newest_first = days.iter().rev().map(|day| day.date).peekable();
    let mut expected = match newest_first.peek() {
        Some(&last) if days_before(today, last) <= 1 => last,
        _ => return 0,
    };
    let mut streak = 0;
    for date in newest_first {
        if date != expected {
            break;
        }
        streak += 1;
        expected = expected.saturating_sub(Span::DAY);
    }
    streak
}

fn days_before(today: Date, date: Date) -> i64 {
    (today - date).whole_days()
}

fn to_nearest(dividend: u128, divisor: u128) -> u128 {
    (dividend + divisor / 2) / divisor
}

fn positive<T: Default + PartialEq>(value: T) -> Option<T> {
    (value != T::default()).then_some(value)
}

fn narrow<T, U: TryFrom<T>>(value: T) -> Result<U, StatsError> {
    U::try_from(value).map_err(|_too_large| StatsError::Corrupt)
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::*;

    const TODAY: Date = date!(2027 - 01 - 20);

    /// Dictated words by how many days ago they were.
    fn dictated(days: &[(i64, u32)]) -> Vec<DayUsage> {
        let mut days: Vec<DayUsage> = days
            .iter()
            .map(|&(ago, words)| DayUsage {
                date: TODAY - Span::days(ago),
                usage: Usage::dictation(words, Duration::ZERO),
            })
            .collect();
        days.sort_by_key(|day| day.date);
        days
    }

    fn summary(days: &[DayUsage]) -> DictationSummary {
        StatsSummary::from_days(days, TODAY)
            .expect("in range")
            .expect("totals")
            .dictation
            .expect("words")
    }

    fn headline(days: &[(i64, u32)]) -> Option<StatsHeadline> {
        summary(&dictated(days)).headline
    }

    fn one_day(usage: Usage) -> DictationSummary {
        summary(&[DayUsage { date: TODAY, usage }])
    }

    #[test]
    fn time_saved_is_typing_time_less_recording_time() {
        let saved = |words, recorded_ms| {
            one_day(Usage::dictation(words, Duration::from_millis(recorded_ms))).time_saved
        };
        assert_eq!(saved(100, 46_200), Some(Duration::from_millis(73_800)));
        assert_eq!(saved(99, 0), None);
        assert_eq!(saved(100, 60_001), None);
        assert_eq!(saved(100, 900_000), None);
    }

    #[test]
    fn speed_is_words_per_minute_of_recording() {
        let speed = |words, seconds| {
            one_day(Usage::dictation(words, Duration::from_secs(seconds))).words_per_minute
        };
        assert_eq!(speed(101, 60), Some(101));
        assert_eq!(speed(99, 60), None);
        assert_eq!(speed(101, 0), None);
        assert_eq!(speed(105, 4_200), Some(2), "1.5 rounds up");
    }

    #[test]
    fn asks_and_transcriptions_alone_make_no_dictation() {
        let usage = Usage::ask()
            .checked_add(Usage::transcription(Duration::from_secs(5)))
            .unwrap();
        let summary = StatsSummary::from_days(&[DayUsage { date: TODAY, usage }], TODAY)
            .unwrap()
            .unwrap();
        assert_eq!(summary.dictation, None);
        assert_eq!(summary.asks, Some(1));
        assert_eq!(summary.transcribed, Some(Duration::from_secs(5)));
    }

    #[test]
    fn a_day_after_today_counts_in_the_total_alone() {
        let summary = summary(&dictated(&[(-1, 150), (10, 900)]));
        assert_eq!(summary.words, 1_050);
        assert_eq!(summary.words_last_7_days, None);
        assert_eq!(summary.active_days, Some(1));
        assert_eq!(summary.days.len(), 1);
        assert_eq!(summary.headline, None);
        assert_eq!(summary.book, Some(BookShare::Percent(1)));
    }

    #[test]
    fn the_week_the_month_and_the_grid_end_today() {
        let summary = summary(&dictated(&[
            (0, 1),
            (6, 2),
            (7, 4),
            (19, 8),
            (20, 16),
            (370, 32),
            (371, 64),
        ]));
        assert_eq!(summary.words, 127);
        assert_eq!(summary.words_last_7_days, Some(3));
        assert_eq!(summary.active_days, Some(4));
        assert_eq!(summary.days.first().map(|day| day.words), Some(32));
    }

    #[test]
    fn a_milestone_is_the_highest_one_passed_this_week() {
        assert_eq!(
            headline(&[(7, 900), (0, 9_200)]),
            Some(StatsHeadline::Milestone { words: 10_000 })
        );
        assert_eq!(
            headline(&[(7, 250_000), (6, 50_000)]),
            Some(StatsHeadline::Milestone { words: 300_000 })
        );
        assert_eq!(headline(&[(7, 1_000), (0, 5)]), None);
    }

    #[test]
    fn a_best_week_needs_four_full_weeks_before_it() {
        let weeks = |first: (i64, u32), this_week| {
            headline(&[first, (27, 10), (20, 10), (13, 10), (7, 10), (0, this_week)])
        };
        assert_eq!(
            weeks((34, 10), 100),
            Some(StatsHeadline::BestWeek { since: None })
        );
        assert_eq!(weeks((33, 10), 100), None);
        assert_eq!(weeks((34, 10), 10), None);
        // The first week is partial, and still held more words.
        let partial = [(35, 500), (34, 10), (27, 10), (20, 10), (13, 10), (0, 100)];
        assert_eq!(
            headline(&partial),
            Some(StatsHeadline::BestWeek {
                since: Some(TODAY - Span::days(35))
            })
        );
    }

    #[test]
    fn a_tie_with_an_older_week_is_the_best_since_it() {
        let weeks = |this_week| {
            headline(&[
                (41, 100),
                (28, 10),
                (21, 10),
                (14, 10),
                (7, 10),
                (0, this_week),
            ])
        };
        assert_eq!(
            weeks(100),
            Some(StatsHeadline::BestWeek {
                since: Some(TODAY - Span::days(35))
            })
        );
        assert_eq!(weeks(101), Some(StatsHeadline::BestWeek { since: None }));
    }

    #[test]
    fn a_streak_lives_until_a_whole_day_passes_without_words() {
        assert_eq!(
            headline(&[(1, 5), (2, 5), (3, 5), (5, 5)]),
            Some(StatsHeadline::Streak { days: 3 })
        );
        assert_eq!(headline(&[(2, 5), (3, 5), (4, 5)]), None);
        assert_eq!(headline(&[(0, 5), (1, 5)]), None);
    }

    #[test]
    fn a_book_is_a_percentage_until_it_is_whole() {
        for (words, expected) in [
            (799, BookShare::Percent(0)),
            (79_999, BookShare::Percent(99)),
            (80_000, BookShare::Tenths(10)),
            (159_999, BookShare::Tenths(20)),
        ] {
            let book = summary(&dictated(&[(40, words)])).book;
            assert_eq!(book, Some(expected), "{words}");
        }
    }

    #[test]
    fn totals_past_what_a_number_holds_are_corrupt() {
        let overflows = |usages: &[Usage]| {
            let days: Vec<DayUsage> = (-1..)
                .zip(usages)
                .map(|(after, &usage)| DayUsage {
                    date: TODAY + Span::days(after),
                    usage,
                })
                .collect();
            matches!(
                StatsSummary::from_days(&days, TODAY),
                Err(StatsError::Corrupt)
            )
        };
        let words = |words| Usage {
            words,
            ..Usage::default()
        };
        assert!(overflows(&[words(u64::MAX), words(1)]));
        assert!(overflows(&[words(u64::MAX / 2)]));
        assert!(overflows(&[Usage {
            words: u64::MAX,
            recorded_ms: 1,
            ..Usage::default()
        }]));
    }
}
