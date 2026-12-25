import XCTest

@testable import Aria

final class PillPickerTests: XCTestCase {
    private let asking = (
        state: PillState.asking("thinking", since: Date(timeIntervalSince1970: 0)), run: RunID.ticket(1)
    )

    func testTheForegroundOutranksAWorkingChat() {
        var picker = PillPicker()
        XCTAssertEqual(picker.selected(fallback: asking)?.state, asking.state)
        XCTAssertEqual(picker.selected(fallback: asking)?.isForeground, false)

        _ = picker.apply(.show(.transcribing, run: .recording(1)))
        XCTAssertEqual(
            picker.selected(fallback: asking),
            PillPicker.Selection(state: .transcribing, run: .recording(1), isForeground: true))
    }

    func testTheFallbackIsNotBuiltWhileSomethingIsInFront() {
        var picker = PillPicker()
        _ = picker.apply(.show(.transcribing, run: nil))
        var isBuilt = false
        _ = picker.selected(
            fallback: {
                isBuilt = true
                return asking
            }())
        XCTAssertFalse(isBuilt)
    }

    func testALiveStateHasNoExpiry() {
        var picker = PillPicker()
        XCTAssertEqual(picker.apply(.show(.transcribing, run: nil)), .changed(expiry: nil))
    }

    func testAnExpiryEndsOnlyThePillItWasSetFor() {
        var picker = PillPicker()
        guard case .changed(let first?) = picker.apply(.show(.cancelled, run: nil)),
            case .changed(let second?) = picker.apply(.show(.cancelled, run: nil))
        else { return XCTFail("a finished pill has a life") }
        XCTAssertEqual(first.life, second.life, "equal lives, so only the pill tells them apart")

        XCTAssertEqual(picker.expire(first), .unchanged)
        XCTAssertEqual(picker.foreground?.state, .cancelled)
        XCTAssertEqual(picker.expire(second), .changed(expiry: nil))
        XCTAssertNil(picker.foreground)
    }

    func testAClearForAnotherRunLeavesTheForegroundAndItsExpiry() {
        var picker = PillPicker()
        _ = picker.apply(.outcome(.failed("couldn’t run"), run: nil))
        XCTAssertEqual(picker.apply(.clear(ifRun: .recording(7))), .unchanged)
        XCTAssertEqual(picker.foreground?.state, .failed("couldn’t run"))

        _ = picker.apply(.show(.transcribing, run: .recording(7)))
        XCTAssertEqual(picker.apply(.clear(ifRun: .recording(7))), .changed(expiry: nil))
        XCTAssertNil(picker.foreground)
    }

    func testAResetClearsWhoeverOwnsTheForeground() {
        var picker = PillPicker()
        _ = picker.apply(.outcome(.replied(copied: false), run: .ticket(9)))
        XCTAssertEqual(picker.apply(.reset), .changed(expiry: nil))
        XCTAssertNil(picker.foreground)
    }

    func testAResetDropsAReplyThatWaited() {
        var picker = PillPicker()
        _ = picker.apply(.show(.transcribing, run: .recording(1)))
        _ = picker.apply(.outcome(.replied(copied: false), run: .ticket(9)))
        _ = picker.apply(.reset)
        guard case .changed(let expiry?) = picker.apply(.show(.cancelled, run: .recording(1)))
        else { return XCTFail("a finished pill has a life") }
        XCTAssertEqual(picker.expire(expiry), .changed(expiry: nil))
        XCTAssertNil(picker.foreground, "a restarted daemon numbers its tickets afresh")
    }
}
