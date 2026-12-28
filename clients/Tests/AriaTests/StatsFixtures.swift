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
        words: UInt64 = 5, last7Days: UInt64? = nil, timeSaved: Duration? = nil, wordsPerMinute: UInt32? = nil,
        headline: StatsHeadline? = nil, book: BookShare? = nil, days: [DayWords] = []
    ) -> DictationSummary {
        DictationSummary(
            words: words, wordsLast7Days: last7Days, timeSaved: timeSaved, wordsPerMinute: wordsPerMinute,
            activeDays: nil, headline: headline, book: book, days: days)
    }
}

extension StatsSummary {
    static func stub(words: UInt64 = 5) -> StatsSummary {
        StatsSummary(today: .at("2026-12-27"), dictation: .stub(words: words), transcribed: nil, asks: nil)
    }
}
