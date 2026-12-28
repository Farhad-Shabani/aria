import XCTest

@testable import Aria

final class StatsGridTests: XCTestCase {
    private func grid(
        _ words: [String: UInt64], today: String, grouping: StatsGrid.Grouping = .daily, firstWeekday: Int = 1
    ) -> StatsGrid {
        StatsGrid(
            days: words.map { DayWords(date: .at($0.key), words: $0.value) }, today: .at(today), grouping: grouping,
            firstWeekday: firstWeekday)
    }

    func testTheLastWeekStartsOnThePersonsFirstWeekdayAndLeavesLaterDaysBlank() {
        // A Wednesday.
        let words: [String: UInt64] = ["2026-12-23": 5]
        XCTAssertEqual(
            grid(words, today: "2026-12-23", firstWeekday: 1).weeks.last?.shades,
            [.empty, .empty, .empty, .fourth, .future, .future, .future])
        XCTAssertEqual(
            grid(words, today: "2026-12-23", firstWeekday: 2).weeks.last?.shades,
            [.empty, .empty, .fourth, .future, .future, .future, .future])
    }

    func testAYearIsFiftyThreeWeeksWithEveryDateOnceAcrossALeapDay() {
        let grid = grid(["2028-02-29": 7], today: "2028-03-04")
        let labels = grid.weeks.flatMap { week in
            guard case .days(let labels) = week.labels else { return [String]() }
            return labels
        }
        XCTAssertEqual(Set(labels).count, 53 * 7)
        XCTAssertEqual(grid.weeks[52].shades, [.empty, .empty, .fourth, .empty, .empty, .empty, .empty])
    }

    func testShadesSplitTheActiveDaysIntoQuarters() {
        let grid = grid(
            ["2026-12-20": 1, "2026-12-21": 2, "2026-12-22": 3, "2026-12-23": 4], today: "2026-12-26")
        XCTAssertEqual(
            grid.weeks.last?.shades, [.first, .second, .third, .fourth, .empty, .empty, .empty])
    }

    func testDaysWithTheSameWordsShareAShade() {
        let grid = grid(["2026-12-20": 9, "2026-12-21": 9, "2026-12-22": 9], today: "2026-12-26")
        XCTAssertEqual(
            grid.weeks.last?.shades, [.fourth, .fourth, .fourth, .empty, .empty, .empty, .empty])
    }

    func testAWeeksBarRisesFromTheBottomAgainstTheBusiestWeek() {
        let words: [String: UInt64] = ["2026-12-13": 70, "2026-12-20": 10, "2026-12-21": 1]
        let grid = grid(words, today: "2026-12-26", grouping: .weekly)
        XCTAssertEqual(grid.weeks[51].shades, Array(repeating: .fourth, count: 7))
        XCTAssertEqual(
            grid.weeks[52].shades, [.empty, .empty, .empty, .empty, .empty, .fourth, .fourth])
    }

    func testWithoutWordsInTheYearEverySquareIsEmpty() {
        for grouping in StatsGrid.Grouping.allCases {
            let grid = grid(["2020-01-01": 5], today: "2026-12-26", grouping: grouping)
            XCTAssertEqual(Set(grid.weeks.flatMap(\.shades).map { "\($0)" }), ["empty"])
        }
    }

    func testNoTwoMonthNamesShareAColumnAndNoneRunsPastTheGrid() {
        let months = grid([:], today: "2026-12-26").months
        XCTAssertEqual(months.count, 12)
        XCTAssertTrue(zip(months, months.dropFirst()).allSatisfy { $1.week - $0.week >= 4 })
        XCTAssertTrue(months.allSatisfy { $0.week < 51 })
    }
}
