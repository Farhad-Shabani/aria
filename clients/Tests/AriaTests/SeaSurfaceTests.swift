import XCTest

@testable import Aria

final class SeaSurfaceTests: XCTestCase {
    private let size = CGSize(width: 800, height: 520)

    func testFlatWaterHoldsStillAndItsFarLineSitsOnTheHorizon() {
        let early = SeaSurface.lines(in: size, at: 0, amplitude: 0, horizon: 0.68)
        let late = SeaSurface.lines(in: size, at: 7.3, amplitude: 0, horizon: 0.68)

        XCTAssertEqual(early.flatMap(\.samples).map(\.point), late.flatMap(\.samples).map(\.point))
        XCTAssertEqual(
            early.first?.samples.map(\.point.y),
            Array(repeating: size.height * 0.68, count: SeaSurface.segmentCount + 1))
    }

    func testSwellsMoveTheWaterOverTime() {
        let early = SeaSurface.lines(in: size, at: 0, amplitude: 1, horizon: 0.68)
        let late = SeaSurface.lines(in: size, at: 1, amplitude: 1, horizon: 0.68)

        XCTAssertNotEqual(early.flatMap(\.samples).map(\.point), late.flatMap(\.samples).map(\.point))
        XCTAssertEqual(early.count, SeaSurface.lineCount)
    }
}
