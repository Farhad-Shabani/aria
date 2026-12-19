import AppKit
import XCTest

@testable import Aria

private func stage(_ stage: Aria_Daemon_V1_DictationStage, recordingID: UInt64 = 0) -> Aria_Daemon_V1_DictationEvent {
    var event = Aria_Daemon_V1_DictationEvent()
    event.stage = stage
    event.recordingID = recordingID
    return event
}

private func update(
    recordingID: UInt64 = 1,
    caret: CGRect? = CGRect(x: 125, y: 100, width: 0, height: 18)
) -> Aria_Daemon_V1_RecordingCaret {
    var update = Aria_Daemon_V1_RecordingCaret()
    update.recordingID = recordingID
    if let caret {
        update.caret.x = caret.origin.x
        update.caret.y = caret.origin.y
        update.caret.width = caret.size.width
        update.caret.height = caret.size.height
    }
    return update
}

final class RecordingCaretStateTests: XCTestCase {
    private let screens = [
        CGRect(x: 0, y: 0, width: 1600, height: 1000),
        CGRect(x: -1600, y: 500, width: 1600, height: 1000),
    ]

    private func recordingState(id: UInt64) -> RecordingCaretState {
        var state = RecordingCaretState()
        state.apply(stage(.recording, recordingID: id))
        return state
    }

    func testTheCaretTracksTheInsertionPointAcrossDisplaysBeforeSpeech() {
        var state = recordingState(id: 1)
        XCTAssertNil(state.frame)
        state.apply(update(caret: CGRect(x: 125, y: 100, width: 0, height: 18)), screens: screens)
        XCTAssertEqual(state.frame, CGRect(x: 124, y: 882, width: 2, height: 6))

        let moved = CGRect(x: -400, y: -50, width: 12, height: 24)
        state.apply(update(caret: moved), screens: screens)
        XCTAssertEqual(state.frame, CGRect(x: -401, y: 1026, width: 2, height: 7))
    }

    func testTheTipCentersOnThinBarsButNotOnWholeCharacters() throws {
        var state = recordingState(id: 1)
        for (width, center) in [(0.0, 125.5), (1.0, 126.0), (2.0, 126.5), (9.0, 125.5)] {
            let caret = CGRect(x: 125.5, y: 100.5, width: width, height: 18)
            state.apply(update(caret: caret), screens: screens)
            let frame = try XCTUnwrap(state.frame)
            XCTAssertEqual(frame.midX, center)
            XCTAssertEqual(frame.minY, 881.5)
        }
    }

    func testTheTintStaysAtTheBottomOfTheCaretEvenWhenLinesTouch() throws {
        var state = recordingState(id: 1)
        for height in [10.0, 13.5, 18.0, 32.0] {
            let caret = CGRect(x: 125, y: 100.25, width: 0, height: height)
            state.apply(update(caret: caret), screens: screens)
            let frame = try XCTUnwrap(state.frame)
            XCTAssertEqual(frame.minY, screens[0].height - caret.maxY)
            XCTAssertLessThanOrEqual(frame.maxY, screens[0].height - caret.maxY + height / 3)
            XCTAssertEqual(frame.width, 2)
            XCTAssertEqual(frame.midX, caret.minX)
        }
    }

    func testTheTintStaysOnTheCaretsScreenAtEitherEdge() {
        var state = recordingState(id: 1)
        state.apply(update(caret: CGRect(x: 0, y: 3, width: 0, height: 18)), screens: screens)
        XCTAssertEqual(state.frame, CGRect(x: 0, y: 979, width: 2, height: 6))
        state.apply(update(caret: CGRect(x: 1599, y: 8, width: 1, height: 18)), screens: screens)
        XCTAssertEqual(state.frame, CGRect(x: 1598, y: 974, width: 2, height: 6))
        state.apply(update(caret: CGRect(x: 125, y: 990, width: 0, height: 18)), screens: screens)
        XCTAssertNil(state.frame)
    }

    func testTheTipUsesTheLowerDisplayWhenTheCaretCrossesTheSeam() {
        var state = recordingState(id: 1)
        let stacked = [screens[0], CGRect(x: 0, y: -900, width: 1600, height: 900)]
        state.apply(update(caret: CGRect(x: 125, y: 994, width: 0, height: 18)), screens: stacked)
        XCTAssertEqual(state.frame, CGRect(x: 124, y: -12, width: 2, height: 6))
        state.apply(update(caret: CGRect(x: 125, y: 982, width: 0, height: 18)), screens: stacked)
        XCTAssertEqual(state.frame, CGRect(x: 124, y: 0, width: 2, height: 6))
    }

    func testOnlyTheCurrentRecordingCanShowMoveOrHideTheCaret() {
        var state = RecordingCaretState()
        state.apply(update(), screens: screens)
        XCTAssertNil(state.frame)
        state.apply(stage(.recording))
        state.apply(update(recordingID: 0), screens: screens)
        XCTAssertNil(state.frame)
        state.apply(stage(.recording, recordingID: 1))
        state.apply(update(), screens: screens)
        state.apply(stage(.recording, recordingID: 2))
        XCTAssertNil(state.frame)
        state.apply(update(), screens: screens)
        XCTAssertNil(state.frame)
        let current = CGRect(x: 125, y: 100, width: 0, height: 18)
        state.apply(update(recordingID: 2, caret: current), screens: screens)
        state.apply(update(caret: nil), screens: screens)
        state.apply(update(caret: CGRect(x: 10, y: 15, width: 0, height: 30)), screens: screens)
        XCTAssertEqual(state.frame, CGRect(x: 124, y: 882, width: 2, height: 6))
    }

    func testAStationaryCaretSurvivesRefreshesAndExpiresIfTheHideIsLost() {
        var state = recordingState(id: 1)
        let start = ContinuousClock.now
        state.apply(update(), screens: screens, now: start)
        state.apply(update(), screens: screens, now: start + .milliseconds(250))
        state.expire(now: start + .milliseconds(999))
        XCTAssertNotNil(state.frame)
        state.expire(now: start + .seconds(1))
        XCTAssertNil(state.frame)
        state.apply(update(), screens: screens, now: start + .seconds(2))
        XCTAssertNotNil(state.frame)
    }

    func testALatePositionCannotExtendTheNextRecordingsDeadline() {
        var state = recordingState(id: 1)
        let start = ContinuousClock.now
        state.apply(update(), screens: screens, now: start)
        state.apply(stage(.recording, recordingID: 2))
        state.apply(update(recordingID: 2), screens: screens, now: start + .milliseconds(250))
        state.apply(update(), screens: screens, now: start + .milliseconds(500))
        state.expire(now: start + .milliseconds(750))
        XCTAssertNotNil(state.frame)
        state.expire(now: start + .seconds(1))
        XCTAssertNil(state.frame)
    }

    func testPressProgressLeavesTheCaretAloneUntilWordsQueueForTheField() {
        let progress: [Aria_Daemon_V1_DictationStage] = [
            .capturing, .loudness, .vocabulary, .speakerChanged, .segmentTranscribed, .segmentDelivered,
            .unspecified, .UNRECOGNIZED(100),
        ]
        var state = recordingState(id: 1)
        state.apply(update(), screens: screens)
        for value in progress {
            state.apply(stage(value))
            XCTAssertNotNil(state.frame, "\(value)")
        }
        state.apply(stage(.segmentQueued))
        XCTAssertNil(state.frame)
        state.apply(update(), screens: screens)
        XCTAssertNotNil(state.frame)
    }

    func testTheEndOfRecordingOrADisconnectRejectsLatePositions() {
        let endings: [Aria_Daemon_V1_DictationStage?] = [
            .transcribing, .delivering, .delivered, .cancelled, .failed, nil,
        ]
        for ending in endings {
            var state = recordingState(id: 1)
            state.apply(update(), screens: screens)
            state.apply(ending.map { stage($0) })
            XCTAssertNil(state.frame, "\(String(describing: ending))")
            state.apply(stage(.returnDropped))
            state.apply(update(), screens: screens)
            XCTAssertNil(state.frame, "\(String(describing: ending))")
        }
    }

    func testMissingOrUnusableGeometryHidesTheCaretWithoutEndingTheRecording() {
        var state = recordingState(id: 1)
        let invalid: [CGRect?] = [
            nil, .zero, CGRect(x: CGFloat.nan, y: 0, width: 0, height: 16),
            CGRect(x: 100, y: 100, width: 0, height: -5),
            CGRect(x: 100, y: 100, width: CGFloat.infinity, height: 16),
            CGRect(x: 100, y: -100, width: 0, height: 1200),
            CGRect(x: 2000, y: 100, width: 0, height: 16),
        ]
        for rect in invalid {
            state.apply(update(), screens: screens)
            XCTAssertNotNil(state.frame)
            state.apply(update(caret: rect), screens: screens)
            XCTAssertNil(state.frame)
        }
        state.apply(update(), screens: screens)
        state.apply(update(), screens: [])
        XCTAssertNil(state.frame)
    }
}

@MainActor
final class RecordingCaretControllerTests: XCTestCase {
    func testTheRenderedTipTracksBothSidesOfAFractionalPoint() throws {
        let overlay = RecordingCaretController()
        let existing = Set(NSApp.windows.map(\.windowNumber))
        overlay.apply(stage(.recording, recordingID: 1))
        defer { overlay.apply(nil) }
        for center in [125.326, 125.574] {
            overlay.apply(update(caret: CGRect(x: center, y: 100, width: 0, height: 18)))
            let panel = try XCTUnwrap(NSApp.windows.first { !existing.contains($0.windowNumber) && $0 is CaretPanel })
            let view = try XCTUnwrap(panel.contentView)
            let image = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
            view.cacheDisplay(in: view.bounds, to: image)
            let row = image.pixelsHigh * 3 / 4
            let pixels = (0..<image.pixelsWide).filter { (image.colorAt(x: $0, y: row)?.alphaComponent ?? 0) > 0.5 }
            let left = try XCTUnwrap(pixels.first)
            let right = try XCTUnwrap(pixels.last)
            let scale = panel.backingScaleFactor
            let drawn = panel.frame.minX + CGFloat(left + right + 1) / (2 * scale)
            XCTAssertEqual(drawn, center, accuracy: 0.5 / scale)
        }
    }

    private func show(_ overlay: RecordingCaretController, at caret: CGRect) throws -> CaretPanel {
        let existing = Set(NSApp.windows.map(\.windowNumber))
        overlay.apply(stage(.recording, recordingID: 1))
        overlay.apply(update(caret: caret))
        return try XCTUnwrap(
            NSApp.windows.first { !existing.contains($0.windowNumber) && $0 is CaretPanel } as? CaretPanel
        )
    }

    func testTheTipNeverTakesFocusOrInterceptsInput() throws {
        let keyWindow = NSApp.keyWindow
        let overlay = RecordingCaretController()
        defer { overlay.apply(nil) }
        let panel = try show(overlay, at: CGRect(x: 125, y: 100, width: 0, height: 18))
        XCTAssertTrue(panel.styleMask.contains(.nonactivatingPanel))
        XCTAssertTrue(panel.ignoresMouseEvents)
        XCTAssertFalse(panel.canBecomeKey)
        XCTAssertFalse(panel.canBecomeMain)
        XCTAssertFalse(panel.isAccessibilityElement())
        XCTAssertTrue(NSApp.keyWindow === keyWindow)
    }

    func testTheRedTipFadesUpTheCaret() throws {
        let overlay = RecordingCaretController()
        defer { overlay.apply(nil) }
        let panel = try show(overlay, at: CGRect(x: 125, y: 100, width: 0, height: 18))
        let view = try XCTUnwrap(panel.contentView)
        let image = try XCTUnwrap(view.bitmapImageRepForCachingDisplay(in: view.bounds))
        view.cacheDisplay(in: view.bounds, to: image)
        let x = image.pixelsWide / 2
        let top = try XCTUnwrap(image.colorAt(x: x, y: 0))
        let middle = try XCTUnwrap(image.colorAt(x: x, y: image.pixelsHigh / 2))
        let tip = try XCTUnwrap(image.colorAt(x: x, y: image.pixelsHigh * 3 / 4)?.usingColorSpace(.sRGB))
        XCTAssertLessThan(top.alphaComponent, 0.2)
        XCTAssertGreaterThan(middle.alphaComponent, top.alphaComponent)
        XCTAssertLessThan(middle.alphaComponent, tip.alphaComponent)
        XCTAssertGreaterThan(tip.alphaComponent, 0.9)
        XCTAssertGreaterThan(tip.redComponent, 0.75)
        XCTAssertLessThan(tip.greenComponent, 0.5)
        XCTAssertLessThan(tip.blueComponent, 0.5)
    }

    func testThePanelFollowsOnlyTheActiveRecording() throws {
        let screen = try XCTUnwrap(NSScreen.screens.first)
        let keyWindow = NSApp.keyWindow
        let overlay = RecordingCaretController()
        defer { overlay.apply(nil) }
        let panel = try show(overlay, at: CGRect(x: 125, y: 100, width: 0, height: 18))
        XCTAssertTrue(panel.isVisible)
        XCTAssertEqual(panel.frame, CGRect(x: 124, y: screen.frame.height - 118, width: 2, height: 6))
        overlay.apply(update(caret: CGRect(x: 240, y: 200, width: 9, height: 25)))
        XCTAssertEqual(panel.frame, CGRect(x: 239, y: screen.frame.height - 225, width: 2, height: 7))
        overlay.apply(update(caret: nil))
        XCTAssertFalse(panel.isVisible)
        overlay.apply(update())
        XCTAssertTrue(panel.isVisible)
        overlay.apply(stage(.transcribing))
        XCTAssertFalse(panel.isVisible)
        overlay.apply(update())
        XCTAssertFalse(panel.isVisible)
        overlay.apply(stage(.recording, recordingID: 2))
        overlay.apply(update(recordingID: 2))
        XCTAssertTrue(panel.isVisible)
        overlay.apply(nil)
        XCTAssertFalse(panel.isVisible)
        XCTAssertTrue(NSApp.keyWindow === keyWindow)
    }
}
