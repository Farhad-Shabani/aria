import XCTest

@testable import Aria

final class GlassLookTests: XCTestCase {
    func testOnlyANearWhiteBackdropGetsBrightGlass() {
        XCTAssertEqual(GlassLook.dark.next(luma: 0.5), .dark)
        XCTAssertEqual(GlassLook.dark.next(luma: 0.75), .bright)
        XCTAssertEqual(GlassLook.bright.next(luma: 0.5), .dark)
    }

    func testABackdropNearTheFlipKeepsTheCurrentLook() {
        XCTAssertEqual(GlassLook.dark.next(luma: 0.65), .dark)
        XCTAssertEqual(GlassLook.bright.next(luma: 0.65), .bright)
    }

    func testTheFirstReadingSwitchesAtOnce() {
        var rule = GlassLookSwitch(look: .dark)
        XCTAssertNil(rule.read(luma: 1, at: Date(timeIntervalSinceReferenceDate: 0)))
        XCTAssertEqual(rule.look, .bright)
    }

    func testASwitchBackWaitsOutTheHold() {
        let start = Date(timeIntervalSinceReferenceDate: 0)
        var rule = GlassLookSwitch(look: .dark)
        _ = rule.read(luma: 1, at: start)

        let wait = rule.read(luma: 0, at: start.addingTimeInterval(0.1))

        XCTAssertEqual(rule.look, .bright)
        XCTAssertEqual(wait, start.addingTimeInterval(GlassLookSwitch.hold))
        XCTAssertNil(rule.settle(at: start.addingTimeInterval(GlassLookSwitch.hold)))
        XCTAssertEqual(rule.look, .dark)
    }

    func testAReadingThatReturnsWithinTheHoldCancelsTheSwitch() {
        let start = Date(timeIntervalSinceReferenceDate: 0)
        var rule = GlassLookSwitch(look: .dark)
        _ = rule.read(luma: 1, at: start)
        _ = rule.read(luma: 0, at: start.addingTimeInterval(0.1))

        XCTAssertNil(rule.read(luma: 1, at: start.addingTimeInterval(0.2)))
        XCTAssertNil(rule.settle(at: start.addingTimeInterval(GlassLookSwitch.hold)))
        XCTAssertEqual(rule.look, .bright)
    }
}
