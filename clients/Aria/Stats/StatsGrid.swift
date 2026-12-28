struct StatsGrid: Equatable {
    enum Grouping: CaseIterable {
        case daily
        case weekly

        var title: String {
            switch self {
            case .daily: "Daily"
            case .weekly: "Weekly"
            }
        }
    }

    enum Shade: Equatable {
        case future
        case empty, first, second, third, fourth
    }

    struct Week: Equatable {
        enum Labels: Equatable {
            /// One for each day up to today.
            case days([String])
            case week(String)
        }

        /// Top to bottom.
        let shades: [Shade]
        let labels: Labels
    }

    /// Where a month’s first full week starts.
    struct Month: Equatable {
        let week: Int
        let name: String
    }

    static let weekCount = 53
    /// A name in the last columns would run past the grid.
    private static let columnsPerMonthName = 2

    let grouping: Grouping
    let weeks: [Week]
    let months: [Month]

    /// `firstWeekday` follows `Calendar.firstWeekday` (Sunday is 1).
    init(days: [DayWords], today: CalendarDay, grouping: Grouping, firstWeekday: Int) {
        let daysIntoWeek = (today.weekday - firstWeekday + CalendarDay.daysPerWeek) % CalendarDay.daysPerWeek
        let start = today.adding(days: -daysIntoWeek - (Self.weekCount - 1) * CalendarDay.daysPerWeek)
        let words = days.wordsByDate
        let columns = (0..<Self.weekCount).map { week in
            (0..<CalendarDay.daysPerWeek).map { start.adding(days: week * CalendarDay.daysPerWeek + $0) }
        }
        self.grouping = grouping
        months = Self.months(startingAt: columns.map { $0[0] })
        switch grouping {
        case .daily:
            let shown = columns.joined().filter { $0 <= today }.compactMap { words[$0] }.filter { $0 > 0 }
            let cuts = Self.cuts(of: shown)
            weeks = columns.map { column in
                Week(
                    shades: column.map { day in
                        day > today ? .future : Self.shade(of: words[day] ?? 0, cuts: cuts)
                    },
                    labels: .days(
                        column.prefix { $0 <= today }.map { DayWords(date: $0, words: words[$0] ?? 0).text }))
            }
        case .weekly:
            let totals = columns.map { $0.reduce(0) { $0 + (words[$1] ?? 0) } }
            let busiest = totals.max() ?? 0
            weeks = zip(columns, totals).map { column, total in
                let height = busiest == 0 ? 0 : Self.height(of: total, busiest: busiest)
                let date = column[0].formatted { $0.month(.wide).day() }
                return Week(
                    shades: (1...CalendarDay.daysPerWeek).reversed().map { $0 <= height ? .fourth : .empty },
                    labels: .week("\(total.dictatedWords) in the week of \(date)"))
            }
        }
    }

    /// Only days with words set the shade thresholds. Ties share a shade.
    private static func cuts(of counts: [UInt64]) -> [UInt64] {
        guard !counts.isEmpty else { return [] }
        let sorted = counts.sorted()
        return [sorted.count / 4, sorted.count / 2, sorted.count * 3 / 4].map { sorted[$0] }
    }

    private static func shade(of words: UInt64, cuts: [UInt64]) -> Shade {
        guard words > 0 else { return .empty }
        return switch cuts.count(where: { words >= $0 }) {
        case 0: .first
        case 1: .second
        case 2: .third
        default: .fourth
        }
    }

    private static func height(of total: UInt64, busiest: UInt64) -> Int {
        Int((Double(total) / Double(busiest) * Double(CalendarDay.daysPerWeek)).rounded(.up))
    }

    private static func months(startingAt starts: [CalendarDay]) -> [Month] {
        starts.enumerated().compactMap { week, start in
            guard start.day <= CalendarDay.daysPerWeek, week < weekCount - columnsPerMonthName else { return nil }
            return Month(week: week, name: start.formatted { $0.month(.abbreviated) })
        }
    }
}
