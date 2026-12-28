import Foundation

extension BinaryInteger {
    func counted(_ singular: String, _ plural: String) -> String {
        "\(formatted()) \(self == 1 ? singular : plural)"
    }

    var dictatedWords: String { self == 0 ? "No words" : counted("word", "words") }
}

extension CalendarDay {
    var longText: String { formatted { $0.weekday(.wide).month(.wide).day() } }
}

extension DayWords {
    var text: String { "\(words.dictatedWords) on \(date.longText)" }
}

extension Duration {
    var roundedText: String {
        func nearest(_ unit: Int64) -> Int64 { (components.seconds + unit / 2) / unit }
        let halfHours = nearest(1800)
        return switch nearest(60) {
        case 0: "Less than a minute"
        case 1..<60: nearest(60).counted("minute", "minutes")
        case _ where halfHours < 20 && !halfHours.isMultiple(of: 2):
            "\((Double(halfHours) / 2).formatted(.number.precision(.fractionLength(1)))) hours"
        default: nearest(3600).counted("hour", "hours")
        }
    }
}

extension StatsHeadline {
    func text(today: CalendarDay) -> String {
        switch self {
        case .milestone(let words): "You passed \(words.counted("word", "words"))"
        case .bestWeek(since: nil): "Your best week yet"
        case .bestWeek(let since?) where today.months(since: since) >= 12: "Your best week in a year"
        case .bestWeek(let since?): "Your best week since \(since.formatted { $0.month(.wide) })"
        case .streak(let days): "\(days.counted("day", "days")) in a row"
        }
    }
}

extension DictationSummary {
    var bookText: String? {
        let wordsPerBook: UInt64 = 80_000
        let percent = words / (wordsPerBook / 100)
        guard percent > 0 else { return nil }
        if percent < 100 { return "\(percent)% of a book" }
        let tenths = (percent + 5) / 10
        if tenths == 10 { return "enough for a book" }
        return "enough for \((Double(tenths) / 10).formatted(.number.precision(.fractionLength(0...1)))) books"
    }
}
