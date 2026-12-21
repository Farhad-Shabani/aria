import SwiftUI
import XCTest

@testable import Aria

final class PillStateTests: XCTestCase {
    private let epoch = Date(timeIntervalSince1970: 1_000)

    func testADroppedReturnKeepsThePillItFollows() {
        let dropped = PillState.returnDropped(after: .delivered(.copied, words: 3))
        XCTAssertEqual(dropped.label(), "copied · 3 words · return skipped")
        XCTAssertEqual(dropped.life, .seconds(4))
        XCTAssertEqual(PillState.returnDropped(after: nil).label(), "return skipped")
        let gap = PillState.recordingWarning(.gap, .delivered(.copied))
        XCTAssertEqual(PillState.returnDropped(after: gap).label(), "copied · audio gap · return skipped")
    }

    func testARefusedPromptReadsAsItsFailedRun() {
        let name = "Formal email to the leadership team"
        XCTAssertEqual(
            PillState.refused(prompt: name, failure: .refused(.promptUnreadable)).label(),
            PillState.failed(PillState.unreadablePrompt).label(prompt: name))
    }

    func testARefusedPromptSaysWhyInAFewWords() {
        func label(_ failure: DaemonFailure) -> String? {
            PillState.refused(prompt: "Polish", failure: failure).label()
        }
        XCTAssertEqual(label(.refused(.promptMissing)), "Polish · prompt not found")
        XCTAssertEqual(label(.refused(.assistantSignedOut)), "Polish · assistant signed out")
        XCTAssertEqual(label(.refused(.busy)), "Polish · couldn’t run")
        XCTAssertEqual(label(.unavailable), "Polish · couldn’t run")
        XCTAssertEqual(PillState.refused(prompt: nil, failure: .unavailable).label(), "couldn’t run")
    }

    func testSilenceEndsWithAQuietMarkInsteadOfRecordingRed() throws {
        let event = StatusEvents.dictation(.failed) { $0.errorCode = .noSpeech }
        let state = try XCTUnwrap(PillState(event))
        XCTAssertEqual(state.label(), "no speech")
        XCTAssertEqual(state.tint, OverlayStyle.quietTint)
        XCTAssertNotEqual(state.tint, PillState.recording(since: epoch).tint)
    }

    func testCanceledAndUnansweredPressesLookDifferentFromRecording() {
        XCTAssertEqual(PillState.recording(since: epoch).tint, OverlayStyle.recordingTint)
        XCTAssertEqual(PillState.cancelled.tint, OverlayStyle.quietTint)
        XCTAssertEqual(PillState.noReply.tint, OverlayStyle.quietTint)
        XCTAssertEqual(PillState.failed("couldn’t transcribe").tint, OverlayStyle.ink)
    }

    @MainActor
    func testReduceMotionKeepsTheTypingHighlightCentered() throws {
        func samples(shouldReduceMotion: Bool) throws -> (left: NSColor, center: NSColor, right: NSColor) {
            let style = TypingStyle(tint: PillState.delivering.tint, shouldReduceMotion: shouldReduceMotion)
            let renderer = ImageRenderer(content: style.line(at: 0.2).background(.black))
            renderer.scale = 4
            let image = NSBitmapImageRep(cgImage: try XCTUnwrap(renderer.cgImage))
            func sample(_ x: Int) throws -> NSColor {
                try XCTUnwrap(image.colorAt(x: x, y: image.pixelsHigh / 2)?.usingColorSpace(.sRGB))
            }
            return try (sample(image.pixelsWide / 4), sample(image.pixelsWide / 2), sample(image.pixelsWide * 3 / 4))
        }
        let still = try samples(shouldReduceMotion: true)
        XCTAssertGreaterThan(still.center.redComponent, still.center.greenComponent)
        XCTAssertGreaterThan(still.center.greenComponent, still.center.blueComponent)
        XCTAssertGreaterThan(still.center.redComponent, still.left.redComponent)
        XCTAssertGreaterThan(still.center.redComponent, still.right.redComponent)
        let moving = try samples(shouldReduceMotion: false)
        XCTAssertGreaterThan(moving.right.redComponent, moving.center.redComponent)
    }

    func testADeliveredPressNamesWhereItsTextWent() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .delivered
        event.outcome = .copied
        event.wordCount = 14
        XCTAssertEqual(PillState(event), .delivered(.copied, words: 14))
        XCTAssertEqual(PillState(event)?.label(), "copied · 14 words")

        event.outcome = .inserted
        event.wordCount = 1
        XCTAssertEqual(PillState(event), .delivered(.inserted, words: 1))
        XCTAssertEqual(PillState(event)?.label(), "1 word")

        // A daemon too old to say, or a press that only wanted its text.
        event.outcome = .unspecified
        XCTAssertEqual(PillState(event), .delivered(.unknown, words: 1))
    }

    func testAnAudioGapWarnsWithoutHidingWhereTheTextWent() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .delivered
        event.recordingIssue = .gap
        event.outcome = .inserted
        XCTAssertEqual(PillState(event)?.label(), "words may be missing")
        XCTAssertEqual(PillState(event)?.life, .seconds(4))
        event.outcome = .copied
        XCTAssertEqual(PillState(event)?.label(), "copied · words may be missing")
        event.outcome = .inHistory
        XCTAssertEqual(PillState(event)?.label(), "saved to history · words may be missing")
    }

    func testAFocusChangeEndsCalmlyWhetherOrNotTextLanded() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .failed
        event.errorCode = .deliveryTargetChanged
        XCTAssertEqual(PillState(event), .interrupted)
        event.errorCode = .deliveryInterrupted
        XCTAssertEqual(PillState(event), .interrupted)
        XCTAssertEqual(PillState(event)?.label(), "stopped · focus moved")
        XCTAssertEqual(PillState.interrupted.life, .seconds(2))
    }

    func testAnAppWithAriaOffSaysSoByName() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .failed
        event.errorCode = .applicationExcluded

        XCTAssertEqual(PillState(event, frontApp: "1Password")?.label(), "off in 1Password")
        XCTAssertEqual(PillState(event, frontApp: nil)?.label(), "off in this app")
        XCTAssertEqual(PillState.excluded(nil).life, .seconds(2))
    }

    func testAPressWithNoTextFieldInFocusSaysSo() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .failed
        event.errorCode = .noTextField

        XCTAssertEqual(PillState(event), .noTextField)
        XCTAssertEqual(PillState(event)?.label(), "no text field")
        XCTAssertEqual(PillState.noTextField.life, .seconds(2))
    }

    func testAPressAfterAFailedModelLoadSaysSo() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .failed
        event.errorCode = .speechModelUnavailable

        XCTAssertEqual(PillState(event), .failed("speech model unavailable"))
    }

    func testASegmentDoesNotChangeThePill() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .segmentTranscribed
        XCTAssertNil(PillState(event))
    }

    func testOnlyAnIPhoneOrAnAppleWatchMarksTheRecording() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .capturing
        func remote(_ device: Aria_Daemon_V1_RecordingDevice) -> CapturedOn? {
            var microphone = Aria_Daemon_V1_RemoteRecording()
            microphone.device = device
            event.remote = microphone
            return CapturedOn(event)
        }

        XCTAssertEqual(remote(.phone), .remote(.phone))
        XCTAssertEqual(remote(.watch), .remote(.watch))
        XCTAssertNil(remote(.unspecified))
        XCTAssertNil(remote(.UNRECOGNIZED(9)))
        event.phone = Aria_Daemon_V1_AttachedPhone()
        XCTAssertEqual(CapturedOn(event), .attachedPhone)
        event.device = Aria_Daemon_V1_MicrophoneDevice()
        XCTAssertNil(CapturedOn(event))
        event.microphone = nil
        XCTAssertNil(CapturedOn(event))
    }

    func testAWatchShowsItsOwnGlyphAndAnIPhoneTheSameOneEitherWay() {
        XCTAssertEqual(CapturedOn.attachedPhone.symbol, "iphone")
        XCTAssertEqual(CapturedOn.remote(.phone).symbol, "iphone")
        XCTAssertEqual(CapturedOn.remote(.watch).symbol, "applewatch")
        XCTAssertEqual(CapturedOn.attachedPhone.accessibilityLabel, "iPhone")
        XCTAssertEqual(CapturedOn.remote(.phone).accessibilityLabel, "iPhone")
        XCTAssertEqual(CapturedOn.remote(.watch).accessibilityLabel, "Apple Watch")
    }

    func testCapturingDoesNotChangeThePill() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .capturing
        event.phone = Aria_Daemon_V1_AttachedPhone()
        XCTAssertNil(PillState(event))
    }

    func testQueuedWordsWaitForTheStartAppUntilTyped() {
        let recording = PillState.recording(since: epoch)

        let notes = StartApp(app: InstalledApp(bundleID: "com.apple.Notes"))
        let waiting = recording.segment(.segmentQueued, startApp: notes)
        XCTAssertEqual(waiting, .recording(since: epoch, waitingFor: notes))
        XCTAssertNil(waiting?.label(), "the start app's icon shows instead")
        let unnamed = StartApp(app: nil)
        XCTAssertEqual(recording.segment(.segmentQueued, startApp: unnamed)?.label(), "waiting")
        XCTAssertEqual(waiting?.segment(.segmentDelivered, startApp: notes), recording)
        XCTAssertNil(PillState.transcribing.segment(.segmentQueued, startApp: notes))
    }

    func testWordsNeverTypedSayWhereTheyAre() {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = .delivered
        event.wordCount = 3
        event.outcome = .inHistory
        XCTAssertEqual(PillState(event)?.label(), "saved to history · 3 words")
        XCTAssertEqual(PillState(event)?.life, .seconds(4))
        event.outcome = .notTyped
        XCTAssertEqual(PillState(event)?.label(), "not typed · 3 words")
        XCTAssertEqual(PillState(event)?.life, .seconds(4))
    }

    func testACopiedNoticeStaysLongerThanATypedOne() {
        XCTAssertEqual(PillState.delivered(.copied, words: 3).life, .seconds(4))
        XCTAssertEqual(PillState.replied(copied: true).life, .seconds(4))
        XCTAssertEqual(PillState.delivered(.inserted, words: 3).life, .milliseconds(1200))
    }

    func testOnlyAFinishedPressLetsGoOfThePill() {
        XCTAssertNil(PillState.recording(since: epoch).life)
        XCTAssertNil(PillState.transcribing.life)
        XCTAssertNotNil(PillState.delivered(.copied, words: 3).life)
        XCTAssertNotNil(PillState.cancelled.life)
        XCTAssertNotNil(PillState.noSpeech.life)
    }

    func testAPromptsNameLeadsItsRunAndAChatNamesNoAssistant() {
        let asking = PillState.asking("reading · +1", since: epoch)
        XCTAssertEqual(asking.label(), "reading · +1")
        XCTAssertEqual(PillState.noReply.label(), "no reply")

        XCTAssertEqual(asking.label(prompt: "Polish"), "Polish · reading · +1")
        XCTAssertEqual(PillState.replied(copied: false).label(prompt: "Polish"), "Polish · replied")
        XCTAssertEqual(PillState.replied(copied: true).label(prompt: "Polish"), "Polish · copied")
        XCTAssertEqual(PillState.transcribing.label(prompt: "Polish"), "Polish · transcribing")
        XCTAssertEqual(PillState.recording(since: epoch).label(prompt: "Polish"), "Polish")
        XCTAssertNil(PillState.recording(since: epoch).label())
    }

    func testALongNameEndsInAnEllipsis() {
        let recording = PillState.recording(since: epoch)
        XCTAssertEqual(recording.label(prompt: "Polish"), "Polish")
        XCTAssertEqual(recording.label(prompt: "Formal email to the leadership team"), "Formal email to the…")
    }

    func testOnlyAriasOwnWorkGlows() {
        XCTAssertFalse(Pill.glows(run: .recording(1), chat: nil, prompt: nil), "dictation")
        XCTAssertTrue(Pill.glows(run: .recording(1), chat: .recording(1), prompt: nil), "a chat")
        XCTAssertFalse(Pill.glows(run: .recording(2), chat: .recording(1), prompt: nil), "a later dictation")
        XCTAssertFalse(Pill.glows(run: .recording(1), chat: nil, prompt: "Polish"), "a prompt")
        XCTAssertTrue(Pill.glows(run: .ticket(7), chat: nil, prompt: nil), "a chat's ticket")
        XCTAssertFalse(Pill.glows(run: .ticket(7), chat: nil, prompt: "Polish"), "a prompt's ticket")
        XCTAssertFalse(Pill.glows(run: nil, chat: nil, prompt: nil))
    }
}
