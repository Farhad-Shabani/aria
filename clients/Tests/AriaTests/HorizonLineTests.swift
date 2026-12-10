import XCTest

@testable import Aria

final class HorizonLineTests: XCTestCase {
    private let width = 800.0
    private let start = Date(timeIntervalSinceReferenceDate: 0)

    func testAGlintRunsOutFromTheMiddleThenTheLineLiesStill() {
        let news = HorizonLine.News(kind: .glint, at: start)
        func glow(atX x: Double, after seconds: Double) -> Double {
            HorizonLine.shape(
                atX: x, width: width, seconds: 0, sway: 0, news: news, now: start.addingTimeInterval(seconds)
            ).glow
        }

        XCTAssertGreaterThan(glow(atX: 400, after: 0), glow(atX: 40, after: 0))
        XCTAssertGreaterThan(glow(atX: 40, after: 1.4), glow(atX: 400, after: 1.4))
        for x in stride(from: 0.0, through: width, by: 20) {
            XCTAssertEqual(glow(atX: x, after: HorizonLine.newsDuration), 0)
        }
    }

    func testWithoutNewsOrSwayTheLineIsFlat() {
        for x in stride(from: 0.0, through: width, by: 20) {
            let shape = HorizonLine.shape(atX: x, width: width, seconds: 5.5, sway: 0, news: nil, now: start)
            XCTAssertEqual(shape.lift, 0)
            XCTAssertEqual(shape.glow, 0)
        }
    }
}
