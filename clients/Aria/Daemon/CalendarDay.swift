import Foundation

/// A date on the calendar, with no time or time zone.
struct CalendarDay: Hashable, Comparable, Sendable {
    static let daysPerWeek = 7
    private static let calendar: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = .gmt
        return calendar
    }()

    let year: Int
    let month: Int
    let day: Int

    /// Nil unless `text` is a real YYYY-MM-DD date.
    init?(_ text: String) {
        guard let match = text.wholeMatch(of: /(\d{4})-(\d{2})-(\d{2})/), let year = Int(match.1),
            let month = Int(match.2), let day = Int(match.3),
            DateComponents(calendar: Self.calendar, year: year, month: month, day: day).isValidDate
        else { return nil }
        self.year = year
        self.month = month
        self.day = day
    }

    private init(_ date: Date) {
        let parts = Self.calendar.dateComponents([.year, .month, .day], from: date)
        (year, month, day) = (parts.year ?? 0, parts.month ?? 0, parts.day ?? 0)
    }

    static func < (lhs: Self, rhs: Self) -> Bool {
        (lhs.year, lhs.month, lhs.day) < (rhs.year, rhs.month, rhs.day)
    }

    private var date: Date {
        Self.calendar.date(from: DateComponents(year: year, month: month, day: day)) ?? .distantPast
    }

    /// 1 for Sunday, as `Calendar.firstWeekday` counts.
    var weekday: Int { Self.calendar.component(.weekday, from: date) }

    func adding(days: Int) -> CalendarDay {
        CalendarDay(Self.calendar.date(byAdding: .day, value: days, to: date) ?? date)
    }

    /// Ignore the day so a month-only label can't refer to the same month last year.
    func months(since earlier: CalendarDay) -> Int {
        (year - earlier.year) * 12 + month - earlier.month
    }

    /// Gregorian, as the grid’s weeks and the daemon’s months are, whatever calendar the Mac uses.
    func formatted(_ parts: (Date.FormatStyle) -> Date.FormatStyle) -> String {
        date.formatted(parts(Date.FormatStyle(calendar: Self.calendar, timeZone: .gmt)))
    }
}
