use std::io::IsTerminal;
use std::time::Duration;

use aria_daemon::{ClientError, DaemonSession, TransportFailure};
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::stats::{StatsHeadline, StatsReport, StatsSummary};
use clap::{Args, Subcommand};
use time::Date;

use super::{answer, confirm, runtime_paths};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub(super) struct StatsArgs {
    #[command(subcommand)]
    command: Option<StatsCommand>,
    /// Print one JSON object instead of text
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand)]
enum StatsCommand {
    /// Delete every daily total. History stays
    Reset {
        /// Skip confirmation (required for noninteractive use)
        #[arg(long)]
        yes: bool,
    },
}

pub(super) fn run(args: StatsArgs) -> anyhow::Result<()> {
    match args.command {
        None => show(args.json),
        Some(StatsCommand::Reset { yes }) => reset(yes),
    }
}

fn show(json: bool) -> anyhow::Result<()> {
    let session = DaemonSession::connect_at(&runtime_paths()?)?;
    let report = session.stats().map_err(stats_error)?;
    if json {
        outln!("{}", report_json(&report))?;
    } else {
        outln!("{}", report_text(&report))?;
    }
    Ok(())
}

fn reset(yes: bool) -> anyhow::Result<()> {
    if !confirm(
        yes,
        std::io::stdin().is_terminal(),
        "resetting stats",
        "Delete every daily total? This cannot be undone. History stays. [y/N] ",
        answer,
    )? {
        outln!("Stats reset cancelled.")?;
        return Ok(());
    }
    let session = DaemonSession::connect_at(&runtime_paths()?)?;
    match session.reset_stats() {
        Ok(()) => {
            outln!("Stats reset.")?;
            Ok(())
        }
        Err(error) if deleted_nothing(&error) => Err(stats_error(error)),
        Err(error) => {
            // Retrying the reset could delete totals recorded since the first attempt.
            if let Ok(report) = session.stats() {
                outln!("{}", report_text(&report))?;
            }
            Err(anyhow::Error::new(error).context(
                "the reset could not be confirmed; check the stats before trying again, as another reset also deletes newer totals",
            ))
        }
    }
}

fn deleted_nothing(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Transport {
            kind: TransportFailure::Unimplemented,
            ..
        } | ClientError::Rpc(RpcFailure {
            code: RpcErrorCode::Busy | RpcErrorCode::Unsupported,
            ..
        })
    )
}

fn stats_error(error: ClientError) -> anyhow::Error {
    let is_older_daemon = matches!(
        error,
        ClientError::Transport {
            kind: TransportFailure::Unimplemented,
            ..
        }
    );
    let error = anyhow::Error::new(error);
    if is_older_daemon {
        return error.context("this daemon has no stats; update Aria and restart the daemon");
    }
    error
}

fn report_text(report: &StatsReport) -> String {
    match report {
        StatsReport::Off { has_totals } => {
            let mut text =
                "stats are off; turn them on with `aria settings set stats.enabled true`"
                    .to_owned();
            if *has_totals {
                text.push_str("\nearlier totals are saved; delete them with `aria stats reset`");
            }
            text
        }
        StatsReport::Empty => "no stats yet".to_owned(),
        StatsReport::Available(summary) => summary_text(summary),
    }
}

fn summary_text(summary: &StatsSummary) -> String {
    let mut lines = Vec::new();
    let mut facts: Vec<(&str, String)> = Vec::new();
    match &summary.dictation {
        Some(dictation) => {
            lines.push(counted(dictation.words, "word"));
            lines.push(match dictation.headline {
                Some(headline) => headline_text(headline, summary.today),
                None => book_text(dictation.words),
            });
            facts.extend(
                [
                    dictation
                        .words_last_7_days
                        .map(|words| ("Last 7 days", counted(words, "word"))),
                    dictation
                        .estimated_time_saved
                        .map(|saved| ("Time saved", estimated(saved))),
                    dictation
                        .words_per_minute
                        .map(|speed| ("Speaking speed", format!("{speed} words per minute"))),
                    dictation
                        .active_days_this_month
                        .map(|days| ("Active this month", counted(days.into(), "day"))),
                ]
                .into_iter()
                .flatten(),
            );
        }
        None => lines.push("no dictation yet".to_owned()),
    }
    facts.extend(
        summary
            .transcribed_duration
            .map(|audio| ("Transcriptions", rounded(audio))),
    );
    facts.extend(
        summary
            .answered_questions
            .map(|asks| ("Chats", counted(asks, "question"))),
    );
    if !facts.is_empty() {
        lines.push(String::new());
        lines.extend(
            facts
                .into_iter()
                .map(|(name, value)| format!("{name:<20}{value}")),
        );
    }
    lines.join("\n")
}

fn headline_text(headline: StatsHeadline, today: Date) -> String {
    match headline {
        StatsHeadline::Milestone { words } => format!("You passed {}", counted(words, "word")),
        StatsHeadline::BestWeek { since: None } => "Your best week yet".to_owned(),
        StatsHeadline::BestWeek { since: Some(since) } if months_between(since, today) >= 12 => {
            "Your best week in a year".to_owned()
        }
        StatsHeadline::BestWeek { since: Some(since) } => {
            format!("Your best week since {}", since.month())
        }
        StatsHeadline::Streak { days } => format!("{days} days in a row"),
    }
}

fn book_percent(words: u64) -> u64 {
    const WORDS_PER_BOOK: u64 = 80_000;
    let percent = words / (WORDS_PER_BOOK / 100);
    if percent < 100 {
        percent
    } else {
        (percent + 5) / 10 * 10
    }
}

fn book_text(words: u64) -> String {
    match book_percent(words) {
        0 => "Less than 1% of a book".to_owned(),
        percent @ 1..100 => format!("{percent}% of a book"),
        100 => "About 1 book's worth".to_owned(),
        percent if percent % 100 == 0 => format!("About {} books' worth", percent / 100),
        percent => format!("About {}.{} books' worth", percent / 100, percent / 10 % 10),
    }
}

/// Ignore the day so a month-only label can't refer to the same month last year.
fn months_between(earlier: Date, later: Date) -> i32 {
    let months = |date: Date| date.year() * 12 + i32::from(u8::from(date.month()));
    months(later) - months(earlier)
}

fn rounded(duration: Duration) -> String {
    let nearest = |unit: u64| (duration.as_secs() + unit / 2) / unit;
    match (nearest(60), nearest(1_800)) {
        (0, _) => "less than 1 min".to_owned(),
        (minutes @ 1..60, _) => format!("{minutes} min"),
        (_, halves @ ..20) if halves % 2 == 1 => format!("{}.5 hr", halves / 2),
        _ => format!("{} hr", grouped(nearest(3_600))),
    }
}

fn estimated(duration: Duration) -> String {
    if duration < Duration::from_secs(30) {
        return rounded(duration);
    }
    format!("about {}", rounded(duration))
}

fn counted(count: u64, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", grouped(count))
}

fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

fn report_json(report: &StatsReport) -> serde_json::Value {
    match report {
        StatsReport::Off { has_totals } => {
            serde_json::json!({ "enabled": false, "has_totals": has_totals })
        }
        StatsReport::Empty => serde_json::json!({ "enabled": true, "has_totals": false }),
        StatsReport::Available(summary) => serde_json::json!({
            "enabled": true,
            "has_totals": true,
            "today": summary.today.to_string(),
            "dictation": summary.dictation.as_ref().map(|dictation| serde_json::json!({
                "words": dictation.words,
                "words_last_7_days": dictation.words_last_7_days,
                "time_saved_secs": dictation.estimated_time_saved.map(|saved| saved.as_secs()),
                "words_per_minute": dictation.words_per_minute,
                "active_days": dictation.active_days_this_month,
                "headline": dictation.headline.map(headline_json),
                "books": book_percent(dictation.words) as f64 / 100.0,
                "days": dictation
                    .days
                    .iter()
                    .map(|day| serde_json::json!({ "date": day.date.to_string(), "words": day.words }))
                    .collect::<Vec<_>>(),
            })),
            "transcribed_secs": summary.transcribed_duration.map(|audio| audio.as_secs()),
            "asks": summary.answered_questions,
        }),
    }
}

fn headline_json(headline: StatsHeadline) -> serde_json::Value {
    match headline {
        StatsHeadline::Milestone { words } => {
            serde_json::json!({ "kind": "milestone", "words": words })
        }
        StatsHeadline::BestWeek { since } => serde_json::json!({
            "kind": "best_week",
            "since": since.map(|since| since.to_string()),
        }),
        StatsHeadline::Streak { days } => serde_json::json!({ "kind": "streak", "days": days }),
    }
}

#[cfg(test)]
mod tests {
    use aria_voice::stats::DictationSummary;
    use time::macros::date;

    use super::*;

    const TODAY: Date = date!(2027 - 01 - 20);

    fn summary() -> StatsSummary {
        StatsSummary {
            today: TODAY,
            dictation: Some(DictationSummary {
                words: 77_683,
                words_last_7_days: Some(3_034),
                estimated_time_saved: Some(Duration::from_secs(54_000)),
                words_per_minute: Some(142),
                active_days_this_month: Some(1),
                headline: Some(StatsHeadline::BestWeek {
                    since: Some(date!(2026 - 11 - 30)),
                }),
                days: Vec::new(),
            }),
            transcribed_duration: Some(Duration::from_secs(20)),
            answered_questions: Some(214),
        }
    }

    #[test]
    fn the_stats_read_as_one_number_a_sentence_and_facts() {
        assert_eq!(
            report_text(&StatsReport::Available(summary())),
            "77,683 words\n\
             Your best week since November\n\
             \n\
             Last 7 days         3,034 words\n\
             Time saved          about 15 hr\n\
             Speaking speed      142 words per minute\n\
             Active this month   1 day\n\
             Transcriptions      less than 1 min\n\
             Chats               214 questions"
        );
        let without_dictation = StatsSummary {
            dictation: None,
            transcribed_duration: None,
            ..summary()
        };
        assert_eq!(
            report_text(&StatsReport::Available(without_dictation)),
            "no dictation yet\n\nChats               214 questions"
        );
    }

    #[test]
    fn stats_that_are_off_show_no_number_in_either_format() {
        let off = StatsReport::Off { has_totals: true };
        assert!(!report_text(&off).contains(|c: char| c.is_ascii_digit()));
        assert_eq!(
            report_json(&off),
            serde_json::json!({ "enabled": false, "has_totals": true })
        );
    }

    #[test]
    fn json_holds_values_rather_than_sentences() {
        let json = report_json(&StatsReport::Available(summary()));
        assert_eq!(
            json["dictation"]["headline"],
            serde_json::json!({ "kind": "best_week", "since": "2026-11-30" })
        );
        assert_eq!(json["dictation"]["books"], serde_json::json!(0.97));
        assert_eq!(json["dictation"]["time_saved_secs"], 54_000);
        assert_eq!(json["dictation"]["active_days"], 1);
        assert_eq!(json["transcribed_secs"], 20);
        assert_eq!(json["asks"], 214);
    }

    #[test]
    fn headlines_name_a_month_until_it_is_a_year_ago() {
        let since = |since| headline_text(StatsHeadline::BestWeek { since }, TODAY);
        assert_eq!(since(None), "Your best week yet");
        assert_eq!(
            since(Some(date!(2026 - 02 - 01))),
            "Your best week since February"
        );
        assert_eq!(
            since(Some(date!(2026 - 01 - 31))),
            "Your best week in a year"
        );
    }

    #[test]
    fn a_book_reads_as_a_percentage_then_books() {
        for (words, text, books) in [
            (799, "Less than 1% of a book", 0.0),
            (800, "1% of a book", 0.01),
            (79_999, "99% of a book", 0.99),
            (80_000, "About 1 book's worth", 1.0),
            (83_999, "About 1 book's worth", 1.0),
            (84_000, "About 1.1 books' worth", 1.1),
            (159_999, "About 2 books' worth", 2.0),
        ] {
            let mut summary = summary();
            let dictation = summary.dictation.as_mut().unwrap();
            dictation.words = words;
            dictation.headline = None;
            let report = StatsReport::Available(summary);
            assert_eq!(report_text(&report).lines().nth(1), Some(text), "{words}");
            assert_eq!(report_json(&report)["dictation"]["books"], books, "{words}");
        }
    }

    #[test]
    fn a_length_rounds_to_minutes_then_half_hours_then_hours() {
        for (seconds, text) in [
            (29, "less than 1 min"),
            (30, "1 min"),
            (59 * 60 + 29, "59 min"),
            (59 * 60 + 30, "1 hr"),
            (74 * 60, "1 hr"),
            (75 * 60, "1.5 hr"),
            (120 * 60, "2 hr"),
            (584 * 60, "9.5 hr"),
            (585 * 60, "10 hr"),
            (630 * 60, "11 hr"),
        ] {
            assert_eq!(rounded(Duration::from_secs(seconds)), text, "{seconds}");
        }
    }

    #[test]
    fn only_a_refusal_proves_that_a_reset_deleted_nothing() {
        let rpc = |code| ClientError::Rpc(RpcFailure::new(code, "refused"));
        let transport = |kind| ClientError::Transport {
            kind,
            message: "lost".into(),
        };
        for error in [
            rpc(RpcErrorCode::Busy),
            rpc(RpcErrorCode::Unsupported),
            transport(TransportFailure::Unimplemented),
        ] {
            assert!(deleted_nothing(&error), "{error}");
        }
        for error in [
            rpc(RpcErrorCode::StatsUnavailable),
            rpc(RpcErrorCode::ShuttingDown),
            rpc(RpcErrorCode::Cancelled),
            transport(TransportFailure::Unavailable),
            ClientError::Timeout(Duration::from_secs(10)),
        ] {
            assert!(!deleted_nothing(&error), "{error}");
        }
    }
}
