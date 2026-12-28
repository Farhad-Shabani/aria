import Foundation

@testable import Aria

extension CalendarDay {
    static func at(_ text: String) -> CalendarDay {
        guard let day = CalendarDay(text) else { fatalError("Not a date: \(text)") }
        return day
    }
}

extension DictationSummary {
    static func stub(
        words: UInt64 = 5, last7Days: UInt64? = nil, estimatedTimeSaved: Duration? = nil,
        wordsPerMinute: UInt32? = nil, headline: StatsHeadline? = nil, days: [DayWords] = []
    ) -> DictationSummary {
        DictationSummary(
            words: words, wordsLast7Days: last7Days, estimatedTimeSaved: estimatedTimeSaved,
            wordsPerMinute: wordsPerMinute, activeDaysThisMonth: nil, headline: headline, days: days)
    }
}

extension StatsSummary {
    static func stub(words: UInt64 = 5) -> StatsSummary {
        StatsSummary(
            today: .at("2026-12-27"), dictation: .stub(words: words), transcribedDuration: nil, answeredQuestions: nil)
    }
}
