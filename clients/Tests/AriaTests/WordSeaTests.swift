import XCTest

@testable import Aria

final class WordSeaTests: XCTestCase {
    private func sea(_ words: [String: UInt64]) -> WordSea {
        WordSea(days: words.map { DayWords(date: .at($0.key), words: $0.value) }, today: .at("2026-12-27"))
    }

    func testEachLineIsSevenDaysAndTheLastEndsToday() {
        let sea = sea(["2026-12-27": 4, "2026-12-21": 3, "2026-12-20": 2, "2026-12-28": 9])
        XCTAssertEqual(sea.weeks.count, 20)
        XCTAssertEqual(sea.last7Days.map(\.words), [3, 0, 0, 0, 0, 0, 4], "Tomorrow comes from a changed clock")
        XCTAssertEqual(sea.weeks[18].last, DayWords(date: .at("2026-12-20"), words: 2))
    }

    func testADayWithoutWordsIsFlatAndAQuietOneStillShows() {
        let sea = sea(["2026-12-27": 10_000, "2026-12-26": 1])
        let heights = sea.last7Days.suffix(3).map(sea.height(of:))
        XCTAssertEqual(heights[0], 0)
        XCTAssertEqual(heights[1], 0.1, accuracy: 0.001)
        XCTAssertEqual(heights[2], 1)
    }

    func testPointingAtACrestFindsItsDay() {
        let size = CGSize(width: 460, height: 200)
        let week = Swell(days: Array(repeating: 1, count: 7), row: WordSea.weekCount - 1, in: size)
        XCTAssertEqual((0..<7).map { WordSeaView.day(at: week.x(ofDay: $0), width: size.width) }, Array(0..<7))
        XCTAssertEqual([-5, 465].map { WordSeaView.day(at: $0, width: size.width) }, [0, 6])
    }
}
