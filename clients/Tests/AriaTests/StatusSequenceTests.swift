import XCTest

@testable import Aria

@MainActor
final class StatusSequenceTests: XCTestCase {
    private typealias Events = StatusEvents

    func testUndoReplacesOnlyItsCancellationAndGetsItsOwnExpiry() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 7))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.clock.advance(by: 0.6)
        status.receive(Events.dictation(.undone, recording: 6))
        XCTAssertEqual(status.shown?.label, "canceled")
        XCTAssertEqual(status.announcements, [])

        status.receive(Events.dictation(.undone, recording: 7))
        status.clock.advance(by: 0.4)
        XCTAssertEqual(status.shown?.label, "undone")
        XCTAssertEqual(status.shown?.state.tint, OverlayStyle.doneTint)
        XCTAssertEqual(status.announcements, ["undone"])
        status.clock.advance(by: 1)
        XCTAssertNil(status.shown)
        status.receive(Events.dictation(.undoRefused, recording: 7))
        XCTAssertNil(status.shown)
    }

    func testUndoRefusedCanArriveAfterCanceledFades() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.clock.advance(by: 0.9)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])

        status.receive(Events.dictation(.undoRefused))
        XCTAssertEqual(status.shown?.label, "couldn’t undo")
        XCTAssertEqual(status.shown?.state.tint, OverlayStyle.quietTint)
        XCTAssertEqual(status.announcements, ["couldn’t undo"])
        status.clock.advance(by: 2.1)
        XCTAssertNil(status.shown)
    }

    func testUndoCannotReplaceANewerPressOrSurviveAStreamReset() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.receive(Events.dictation(.recording, recording: 2))
        status.receive(Events.dictation(.undone))
        status.receive(Events.dictation(.undoRefused, recording: 2))
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))

        status.receive(Events.dictation(.cancelled, recording: 0))
        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        status.receive(Events.dictation(.undone, recording: 2))
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])
    }

    func testUndoLeavesAnUnrelatedNoticeAndItsExpiryAlone() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.cancelled, recording: 0))
        status.refuse(prompt: "Polish")
        status.clock.advance(by: 4)
        status.receive(Events.dictation(.undone))
        XCTAssertEqual(status.shown?.label, "Polish · file unavailable")
        status.clock.advance(by: 1.1)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.announcements, [])
    }

    func testAChatReplyReplacesARecordingThatDoesNotComeBack() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 1))
        let second = status.clock.now
        status.receive(Events.chat(.working, ticket: 2))
        status.receive(Events.dictation(.recording, recording: 1))
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))

        status.receive(Events.chat(.replied, ticket: 1))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        status.clock.advance(by: 1.3)
        XCTAssertEqual(status.controller.live, .asking("thinking", since: second))
    }

    func testADroppedReturnBuildsOnlyOnTheForeground() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 1))
        XCTAssertEqual(status.shown?.label, "thinking")

        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "return not sent")
    }

    func testADroppedReturnKeepsThePressItFollows() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        status.receive(Events.delivered(outcome: .copied, words: 3))
        status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "copied · 3 words · return not sent")
    }

    func testALostStreamClearsEverythingAndForgetsTheAskRecording() {
        let status = StatusHarness()
        status.controller.noteAsk(.recording(5))
        status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, true)
        status.receive(Events.chat(.replied, ticket: 9))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)

        // The next daemon numbers its recordings from 1 again, so 5 is a new press.
        status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, false)
    }

    func testATranscriptOnlyDeliveryClearsItsOwnRecording() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 8) { $0.route = .transcriptOnly })
        status.receive(Events.delivered(recording: 8, outcome: .inserted, words: 2))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testARejectedClearKeepsTheRefusalsOwnExpiry() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 7) { $0.route = .transcriptOnly })
        status.receive(Events.dictation(.transcribing, recording: 7))
        status.refuse(prompt: "Polish")
        let refusal = status.controller.live
        XCTAssertEqual(refusal, .failed("Polish · file unavailable"))

        status.clock.advance(by: 4)
        status.receive(Events.delivered(recording: 7, outcome: .inserted, words: 2))
        XCTAssertEqual(status.controller.live, refusal)

        status.clock.advance(by: 0.9)
        XCTAssertEqual(status.controller.live, refusal)
        status.clock.advance(by: 0.2)
        XCTAssertNil(status.controller.live)
    }

    func testARecordingsVocabularyShowsUntilTheNextRecording() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))

        status.receive(Events.dictation(.vocabulary, recording: 2) { $0.readiness = .ready })
        XCTAssertNil(status.shown?.vocabulary)

        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .loading })
        XCTAssertEqual(status.shown?.vocabulary, .loading)
        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .ready })
        XCTAssertEqual(status.shown?.vocabulary, .ready)
        status.receive(Events.dictation(.vocabulary, recording: 3) { $0.readiness = .empty })
        XCTAssertNil(status.shown?.vocabulary)

        status.receive(Events.dictation(.recording, recording: 4))
        XCTAssertNil(status.shown?.vocabulary)
    }

    func testATooQuietRecordingSaysSoOnceUntilItIsAudibleOrOver() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 2) { $0.loudness = .tooQuiet })
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .tooQuiet })
        XCTAssertEqual(status.shown?.isTooQuiet, true)
        status.receive(Events.dictation(.capturing, recording: 3))
        XCTAssertEqual(status.announcements, [Pill.tooQuiet])
        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .audible })
        XCTAssertEqual(status.shown?.isTooQuiet, false)

        status.receive(Events.dictation(.loudness, recording: 3) { $0.loudness = .tooQuiet })
        status.receive(Events.dictation(.transcribing, recording: 3))
        XCTAssertEqual(status.shown?.isTooQuiet, false)
        status.receive(Events.dictation(.recording, recording: 4))
        XCTAssertEqual(status.shown?.isTooQuiet, false)
    }

    func testTheShownPillRedrawsWhileItsStateStays() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        let recording = status.controller.live

        status.receive(Events.dictation(.capturing, recording: 3) { $0.phone = .init() })
        XCTAssertEqual(status.shown?.capturedOn, .attachedPhone)

        status.receive(
            Events.dictation(.speakerChanged, recording: 3) { $0.heard = .keptOut })
        XCTAssertEqual(status.shown?.voice, .keptOut)

        status.promptNames[.recording(3)] = "Polish"
        status.promptRunsChanged.send()
        XCTAssertEqual(status.shown?.label, "Polish")
        XCTAssertEqual(status.shown?.glows, false)
        XCTAssertEqual(status.controller.live, recording)
    }

    func testARedrawLeavesTheExpiryRunning() {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording, recording: 3))
        status.receive(Events.delivered(recording: 3, outcome: .inserted, words: 1))
        status.clock.advance(by: 1)
        status.promptNames[.recording(3)] = "Polish"
        status.promptRunsChanged.send()
        XCTAssertEqual(status.shown?.label, "Polish · 1 word")

        status.clock.advance(by: 0.3)
        XCTAssertNil(status.controller.live)
    }

    func testASwitchedOffPillHidesWhileTheMenuBarFollows() async {
        let status = StatusHarness()
        status.receive(Events.dictation(.recording))
        XCTAssertNotNil(status.shown)

        status.isEnabled = false
        NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: nil)
        // The controller hears the notice on the main operation queue. An
        // operation queued after it runs once the controller has.
        await withCheckedContinuation { continuation in
            OperationQueue.main.addOperation { continuation.resume() }
        }
        XCTAssertNil(status.shown)
        let draws = status.draws.count

        status.receive(Events.dictation(.transcribing))
        XCTAssertEqual(status.controller.live, .transcribing)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.draws.count, draws)
    }

    func testAReplacedNoticeNeverEndsTheOneThatReplacedIt() {
        let status = StatusHarness()
        status.controller.noteDelivery(.success(.copied))
        status.refuse(prompt: "Polish")
        let refusal = status.controller.live
        XCTAssertEqual(refusal, .failed("Polish · file unavailable"))

        // The copied reply would have ended at 4 seconds, the refusal at 5.
        status.clock.advance(by: 4.1)
        XCTAssertEqual(status.controller.live, refusal)
        status.clock.advance(by: 1)
        XCTAssertNil(status.controller.live)
    }

    func testQueuedWordsWaitForTheStartAppUntilOneTypes() {
        let status = StatusHarness()
        // An app with no bundle ID has no icon, so the pill says "waiting".
        status.frontmostApp = nil
        status.receive(Events.dictation(.recording))
        status.receive(Events.dictation(.segmentQueued))
        XCTAssertEqual(status.shown?.label, "waiting")

        status.receive(Events.dictation(.segmentDelivered))
        XCTAssertNil(status.shown?.label)
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))
    }

    func testAChatClaimedAfterItShowedLeavesThePillWithItsReply() {
        let status = StatusHarness()
        status.receive(Events.chat(.working, ticket: 4))
        XCTAssertEqual(status.shown?.label, "thinking")

        // The palette learns it owns the ticket only after the pill showed it.
        status.controller.skips = { $0 == 4 }
        status.receive(Events.chat(.replied, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testAChatSomethingElseShowsNeverReachesThePill() {
        let status = StatusHarness()
        status.controller.skips = { $0 == 4 }
        status.receive(Events.chat(.working, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }
}
