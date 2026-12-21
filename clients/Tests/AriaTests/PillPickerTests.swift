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

        picker.expire(first)
        XCTAssertEqual(picker.foreground?.state, .cancelled)
        picker.expire(second)
        XCTAssertNil(picker.foreground)
    }

    func testAnUpdateForAnotherRecordingLeavesTheForegroundAndItsExpiry() {
        var picker = PillPicker()
        let state = PillState.failed("couldn’t run")
        guard case .changed(let expiry?) = picker.apply(.show(state, run: .recording(8))) else {
            return XCTFail("a failure has a life")
        }
        XCTAssertEqual(picker.apply(.update(nil, ifRun: .recording(7))), .unchanged)
        let warning = PillState.recordingWarning(.gap, .delivered(.unknown))
        XCTAssertEqual(picker.apply(.update(warning, ifRun: .recording(7))), .unchanged)
        XCTAssertEqual(picker.foreground?.state, state)
        picker.expire(expiry)
        XCTAssertNil(picker.foreground)
    }

    func testAnUpdateCanReplaceOrClearItsOwnRecording() {
        var picker = PillPicker()
        _ = picker.apply(.show(.transcribing, run: .recording(7)))
        let warning = PillState.recordingWarning(.gap, .delivered(.unknown))
        guard case .changed(let expiry?) = picker.apply(.update(warning, ifRun: .recording(7))) else {
            return XCTFail("a warning has a life")
        }
        XCTAssertEqual(expiry.life, warning.life)
        XCTAssertEqual(picker.foreground, PillPicker.Foreground(state: warning, run: .recording(7)))
        XCTAssertEqual(picker.apply(.update(nil, ifRun: .recording(7))), .changed(expiry: nil))
        XCTAssertNil(picker.foreground)
    }

    func testAResetClearsWhoeverOwnsTheForeground() {
        var picker = PillPicker()
        _ = picker.apply(.show(.replied(copied: false), run: .ticket(9)))
        XCTAssertEqual(picker.apply(.reset), .changed(expiry: nil))
        XCTAssertNil(picker.foreground)
    }
}
