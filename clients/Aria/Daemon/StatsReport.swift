import SwiftProtobuf

enum StatsReport: Equatable, Sendable {
    case off(hasTotals: Bool)
    case empty
    case available(StatsSummary)
}

/// Missing values don't always mean zero. Some estimates need more dictation.
struct StatsSummary: Equatable, Sendable {
    let today: CalendarDay
    let dictation: DictationSummary?
    let transcribed: Duration?
    let asks: UInt64?
}

struct DictationSummary: Equatable, Sendable {
    let words: UInt64
    let wordsLast7Days: UInt64?
    let timeSaved: Duration?
    let wordsPerMinute: UInt32?
    let activeDays: UInt32?
    let headline: StatsHeadline?
    let book: BookShare?
    /// Days with words, oldest first.
    let days: [DayWords]
}

struct DayWords: Equatable, Sendable {
    let date: CalendarDay
    let words: UInt64
}

extension [DayWords] {
    var wordsByDate: [CalendarDay: UInt64] {
        Dictionary(lazy.map { ($0.date, $0.words) }, uniquingKeysWith: { $1 })
    }
}

enum StatsHeadline: Equatable, Sendable {
    case milestone(words: UInt64)
    /// `since` is nil when no earlier week had as many words.
    case bestWeek(since: CalendarDay?)
    case streak(days: UInt32)
}

enum BookShare: Equatable, Sendable {
    case percent(UInt32)
    case tenths(UInt32)
}

extension StatsReport {
    init(_ response: Aria_Daemon_V1_GetStatsResponse) throws {
        self =
            switch response.state {
            case .off(let off): .off(hasTotals: off.hasTotals_p)
            case .empty: .empty
            case .summary(let summary): .available(try StatsSummary(summary))
            case nil: throw DaemonFailure.invalidResponse
            }
    }
}

extension StatsSummary {
    init(_ summary: Aria_Daemon_V1_StatsSummary) throws {
        today = try CalendarDay(wire: summary.today)
        dictation = summary.hasDictation ? try DictationSummary(summary.dictation) : nil
        transcribed = summary.hasTranscribed ? try Duration(wire: summary.transcribed) : nil
        asks = summary.hasAsks ? summary.asks : nil
    }
}

extension DictationSummary {
    fileprivate init(_ summary: Aria_Daemon_V1_DictationSummary) throws {
        words = summary.words
        wordsLast7Days = summary.hasWordsLast7Days ? summary.wordsLast7Days : nil
        timeSaved = summary.hasTimeSaved ? try Duration(wire: summary.timeSaved) : nil
        wordsPerMinute = summary.hasWordsPerMinute ? summary.wordsPerMinute : nil
        activeDays = summary.hasActiveDays ? summary.activeDays : nil
        headline = try StatsHeadline(summary.headline)
        book = BookShare(summary.book)
        days = try summary.days.map { DayWords(date: try CalendarDay(wire: $0.date), words: $0.words) }
        guard zip(days, days.dropFirst()).allSatisfy({ $0.date < $1.date }) else {
            throw DaemonFailure.invalidResponse
        }
    }
}

extension StatsHeadline {
    /// Nil for a kind that only a newer daemon knows.
    fileprivate init?(_ headline: Aria_Daemon_V1_StatsHeadline) throws {
        switch headline.kind {
        case .milestoneWords(let words): self = .milestone(words: words)
        case .bestWeek(let week): self = .bestWeek(since: week.hasSince ? try CalendarDay(wire: week.since) : nil)
        case .streakDays(let days): self = .streak(days: days)
        case nil: return nil
        }
    }
}

extension BookShare {
    /// Nil for a share that only a newer daemon knows.
    fileprivate init?(_ book: Aria_Daemon_V1_BookShare) {
        switch book.share {
        case .percent(let percent): self = .percent(percent)
        case .tenths(let tenths): self = .tenths(tenths)
        case nil: return nil
        }
    }
}

extension CalendarDay {
    fileprivate init(wire text: String) throws {
        guard let day = CalendarDay(text) else { throw DaemonFailure.invalidResponse }
        self = day
    }
}

extension Duration {
    fileprivate init(wire duration: Google_Protobuf_Duration) throws {
        guard duration.seconds >= 0, duration.nanos >= 0 else { throw DaemonFailure.invalidResponse }
        self = .seconds(duration.seconds) + .nanoseconds(Int64(duration.nanos))
    }
}
