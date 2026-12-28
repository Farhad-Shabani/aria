use aria_voice::stats::{DayWords, DictationSummary, StatsHeadline, StatsReport, StatsSummary};
use time::Date;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;

use super::{ProtocolError, duration, wire, wire_duration};
use wire::get_stats_response::State;
use wire::stats_headline::Kind;

const DATE: &[BorrowedFormatItem<'_>] = format_description!("[year]-[month]-[day]");

fn date(text: &str, field: &'static str) -> Result<Date, ProtocolError> {
    Date::parse(text, DATE).map_err(|_| ProtocolError::OutOfRange(field))
}

impl From<StatsReport> for wire::GetStatsResponse {
    fn from(report: StatsReport) -> Self {
        let state = match report {
            StatsReport::Off { has_totals } => State::Off(wire::StatsOff { has_totals }),
            StatsReport::Empty => State::Empty(wire::StatsEmpty {}),
            StatsReport::Available(summary) => State::Summary(summary.into()),
        };
        Self { state: Some(state) }
    }
}

impl TryFrom<wire::GetStatsResponse> for StatsReport {
    type Error = ProtocolError;

    fn try_from(response: wire::GetStatsResponse) -> Result<Self, Self::Error> {
        Ok(
            match response
                .state
                .ok_or(ProtocolError::MissingBody("stats state"))?
            {
                State::Off(wire::StatsOff { has_totals }) => Self::Off { has_totals },
                State::Empty(wire::StatsEmpty {}) => Self::Empty,
                State::Summary(summary) => Self::Available(summary.try_into()?),
            },
        )
    }
}

impl From<StatsSummary> for wire::StatsSummary {
    fn from(summary: StatsSummary) -> Self {
        Self {
            today: summary.today.to_string(),
            dictation: summary.dictation.map(Into::into),
            transcribed_duration: summary.transcribed_duration.map(wire_duration),
            answered_questions: summary.answered_questions,
        }
    }
}

impl TryFrom<wire::StatsSummary> for StatsSummary {
    type Error = ProtocolError;

    fn try_from(summary: wire::StatsSummary) -> Result<Self, Self::Error> {
        Ok(Self {
            today: date(&summary.today, "stats date")?,
            dictation: summary.dictation.map(TryInto::try_into).transpose()?,
            transcribed_duration: summary
                .transcribed_duration
                .map(|audio| duration(audio, "transcribed time"))
                .transpose()?,
            answered_questions: summary.answered_questions,
        })
    }
}

impl From<DictationSummary> for wire::DictationSummary {
    fn from(summary: DictationSummary) -> Self {
        Self {
            words: summary.words,
            words_last_7_days: summary.words_last_7_days,
            estimated_time_saved: summary.estimated_time_saved.map(wire_duration),
            words_per_minute: summary.words_per_minute,
            active_days_this_month: summary.active_days_this_month,
            headline: summary.headline.map(Into::into),
            days: summary
                .days
                .into_iter()
                .map(|day| wire::DayWords {
                    date: day.date.to_string(),
                    words: day.words,
                })
                .collect(),
        }
    }
}

impl TryFrom<wire::DictationSummary> for DictationSummary {
    type Error = ProtocolError;

    fn try_from(summary: wire::DictationSummary) -> Result<Self, Self::Error> {
        let days = summary
            .days
            .into_iter()
            .map(|day| {
                Ok(DayWords {
                    date: date(&day.date, "stats date")?,
                    words: day.words,
                })
            })
            .collect::<Result<Vec<_>, ProtocolError>>()?;
        if !days.is_sorted_by(|day, next| day.date < next.date) {
            return Err(ProtocolError::OutOfRange("the order of stats dates"));
        }
        Ok(Self {
            words: summary.words,
            words_last_7_days: summary.words_last_7_days,
            estimated_time_saved: summary
                .estimated_time_saved
                .map(|saved| duration(saved, "time saved"))
                .transpose()?,
            words_per_minute: summary.words_per_minute,
            active_days_this_month: summary.active_days_this_month,
            headline: summary
                .headline
                .and_then(|headline| headline.kind)
                .map(StatsHeadline::try_from)
                .transpose()?,
            days,
        })
    }
}

impl From<StatsHeadline> for wire::StatsHeadline {
    fn from(headline: StatsHeadline) -> Self {
        let kind = match headline {
            StatsHeadline::Milestone { words } => Kind::MilestoneWords(words),
            StatsHeadline::BestWeek { since } => Kind::BestWeek(wire::BestWeek {
                since: since.map(|since| since.to_string()),
            }),
            StatsHeadline::Streak { days } => Kind::StreakDays(days),
        };
        Self { kind: Some(kind) }
    }
}

impl TryFrom<Kind> for StatsHeadline {
    type Error = ProtocolError;

    fn try_from(kind: Kind) -> Result<Self, Self::Error> {
        Ok(match kind {
            Kind::MilestoneWords(words) => Self::Milestone { words },
            Kind::BestWeek(wire::BestWeek { since }) => Self::BestWeek {
                since: since.map(|since| date(&since, "best week")).transpose()?,
            },
            Kind::StreakDays(days) => Self::Streak { days },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use time::macros::date;

    use super::*;

    fn summary(headline: Option<StatsHeadline>) -> StatsSummary {
        StatsSummary {
            today: date!(2027 - 01 - 20),
            dictation: Some(DictationSummary {
                words: 77_683,
                words_last_7_days: Some(3_034),
                estimated_time_saved: Some(Duration::from_millis(73_800)),
                words_per_minute: None,
                active_days_this_month: Some(21),
                headline,
                days: vec![
                    DayWords {
                        date: date!(2026 - 12 - 31),
                        words: 3,
                    },
                    DayWords {
                        date: date!(2027 - 01 - 20),
                        words: 5,
                    },
                ],
            }),
            transcribed_duration: Some(Duration::from_secs(90)),
            answered_questions: Some(2),
        }
    }

    #[test]
    fn every_report_survives_the_wire() {
        let summaries = [
            summary(None),
            summary(Some(StatsHeadline::Milestone { words: 10_000 })),
            summary(Some(StatsHeadline::BestWeek { since: None })),
            summary(Some(StatsHeadline::BestWeek {
                since: Some(date!(2026 - 11 - 30)),
            })),
            summary(Some(StatsHeadline::Streak { days: 12 })),
        ];
        let reports = summaries.map(StatsReport::Available).into_iter().chain([
            StatsReport::Off { has_totals: true },
            StatsReport::Off { has_totals: false },
            StatsReport::Empty,
        ]);
        for report in reports {
            let sent = wire::GetStatsResponse::from(report.clone());
            assert_eq!(StatsReport::try_from(sent).unwrap(), report);
        }
    }

    #[test]
    fn an_unknown_headline_is_ignored() {
        let mut sent = wire::StatsSummary::from(summary(None));
        let dictation = sent.dictation.as_mut().unwrap();
        dictation.headline = Some(wire::StatsHeadline { kind: None });
        assert_eq!(StatsSummary::try_from(sent).unwrap(), summary(None));
    }

    #[test]
    fn impossible_dates_and_lengths_are_refused() {
        let refuses = |break_it: fn(&mut wire::StatsSummary)| {
            let mut sent = wire::StatsSummary::from(summary(None));
            break_it(&mut sent);
            StatsSummary::try_from(sent).is_err()
        };
        assert!(refuses(|sent| sent.today = "2027-02-30".to_owned()));
        assert!(refuses(|sent| sent
            .dictation
            .as_mut()
            .unwrap()
            .days
            .reverse()));
        assert!(refuses(|sent| {
            sent.transcribed_duration = Some(prost_types::Duration {
                seconds: -1,
                nanos: 0,
            });
        }));
    }
}
