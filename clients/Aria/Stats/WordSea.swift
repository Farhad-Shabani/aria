struct WordSea: Equatable {
    static let weekCount = 20
    /// Keep a single word visible next to the busiest day.
    private static let leastHeight = 0.1

    /// Oldest first. The last one ends today.
    let weeks: [[DayWords]]
    private let busiest: UInt64

    var last7Days: [DayWords] { weeks[Self.weekCount - 1] }

    init(days: [DayWords], today: CalendarDay) {
        let words = days.wordsByDate
        let start = 1 - Self.weekCount * CalendarDay.daysPerWeek
        weeks = (0..<Self.weekCount).map { week in
            (0..<CalendarDay.daysPerWeek).map { day in
                let date = today.adding(days: start + week * CalendarDay.daysPerWeek + day)
                return DayWords(date: date, words: words[date] ?? 0)
            }
        }
        busiest = weeks.joined().lazy.map(\.words).max() ?? 0
    }

    /// 0 for a day without words, and 1 for the busiest.
    func height(of day: DayWords) -> Double {
        guard day.words > 0 else { return 0 }
        return Self.leastHeight + (1 - Self.leastHeight) * Double(day.words) / Double(busiest)
    }
}
