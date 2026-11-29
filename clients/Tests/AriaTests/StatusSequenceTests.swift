import XCTest

@testable import Aria

/// The status pill's rules, as the event sequences that show them. Each test
/// drives the production `StatusController` through `StatusHarness`.
@MainActor
final class StatusSequenceTests: XCTestCase {
    private typealias Events = StatusEvents

    func testAChatReplyReplacesARecordingThatDoesNotComeBack() async {
        let status = StatusHarness()
        await status.receive(Events.chat(.working, ticket: 1))
        let second = status.clock.now
        await status.receive(Events.chat(.working, ticket: 2))
        await status.receive(Events.dictation(.recording, recording: 1))
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))

        await status.receive(Events.chat(.replied, ticket: 1))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        await status.clock.advance(by: 1.3)
        XCTAssertEqual(status.controller.live, .asking("thinking", since: second))
    }

    func testADroppedReturnBuildsOnlyOnTheForeground() async {
        let status = StatusHarness()
        await status.receive(Events.chat(.working, ticket: 1))
        XCTAssertEqual(status.shown?.label, "thinking")

        await status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "return not sent")
    }

    func testADroppedReturnKeepsThePressItFollows() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording))
        await status.receive(
            Events.dictation(.delivered) {
                $0.outcome = .copied
                $0.wordCount = 3
            })
        await status.receive(Events.dictation(.returnDropped))
        XCTAssertEqual(status.shown?.label, "copied · 3 words · return not sent")
    }

    func testALostStreamClearsEverythingAndForgetsTheAskRecording() async {
        let status = StatusHarness()
        status.controller.noteAsk(.recording(5))
        await status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, true)
        await status.receive(Events.chat(.replied, ticket: 9))
        XCTAssertEqual(status.controller.live, .replied(copied: false))

        await status.receive(nil as Aria_Daemon_V1_DictationEvent?)
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)

        // The next daemon numbers its recordings from 1 again, so 5 is a new press.
        await status.receive(Events.dictation(.recording, recording: 5))
        XCTAssertEqual(status.shown?.glows, false)
    }

    func testATranscriptOnlyDeliveryClearsItsOwnRecording() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording, recording: 8) { $0.route = .transcriptOnly })
        await status.receive(
            Events.dictation(.delivered, recording: 8) {
                $0.outcome = .inserted
                $0.wordCount = 2
            })
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testARejectedClearKeepsTheRefusalsOwnExpiry() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording, recording: 7) { $0.route = .transcriptOnly })
        await status.receive(Events.dictation(.transcribing, recording: 7))
        await status.refuse(prompt: "Polish")
        let refusal = status.controller.live
        XCTAssertEqual(refusal, .failed("Polish · file unavailable"))

        await status.clock.advance(by: 4)
        await status.receive(
            Events.dictation(.delivered, recording: 7) {
                $0.outcome = .inserted
                $0.wordCount = 2
            })
        XCTAssertEqual(status.controller.live, refusal)

        await status.clock.advance(by: 0.9)
        XCTAssertEqual(status.controller.live, refusal)
        await status.clock.advance(by: 0.2)
        XCTAssertNil(status.controller.live)
    }

    func testTheShownPillRedrawsWhileItsStateStays() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording, recording: 3))
        let recording = status.controller.live

        await status.receive(Events.dictation(.capturing, recording: 3) { $0.phone = .init() })
        XCTAssertEqual(status.shown?.capturedOn, .attachedPhone)

        await status.receive(
            Events.dictation(.speakerChanged, recording: 3) { $0.heard = .keptOut })
        XCTAssertEqual(status.shown?.voice, .keptOut)

        status.promptNames[.recording(3)] = "Polish"
        status.controller.promptRunsChanged()
        XCTAssertEqual(status.shown?.label, "Polish")
        XCTAssertEqual(status.shown?.glows, false)
        XCTAssertEqual(status.controller.live, recording)
    }

    func testARedrawLeavesTheExpiryRunning() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording, recording: 3))
        await status.receive(
            Events.dictation(.delivered, recording: 3) {
                $0.outcome = .inserted
                $0.wordCount = 1
            })
        await status.clock.advance(by: 1)
        status.promptNames[.recording(3)] = "Polish"
        status.controller.promptRunsChanged()
        XCTAssertEqual(status.shown?.label, "Polish · 1 word")

        await status.clock.advance(by: 0.3)
        XCTAssertNil(status.controller.live)
    }

    func testASwitchedOffPillHidesWhileTheMenuBarFollows() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording))
        XCTAssertNotNil(status.shown)

        await status.setEnabled(false)
        XCTAssertNil(status.shown)
        let draws = status.draws.count

        await status.receive(Events.dictation(.transcribing))
        XCTAssertEqual(status.controller.live, .transcribing)
        XCTAssertNil(status.shown)
        XCTAssertEqual(status.draws.count, draws)
    }

    func testANewNoticeAtTheSameInstantKeepsItsOwnExpiry() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording, recording: 2))
        status.controller.noteDelivery(.success(.copied))
        await status.receive(
            Events.dictation(.delivered, recording: 2) {
                $0.outcome = .copied
                $0.wordCount = 2
            })
        XCTAssertEqual(status.controller.live, .delivered(.copied, words: 2))

        await status.clock.advance(by: 3.9)
        XCTAssertEqual(status.controller.live, .delivered(.copied, words: 2))
        await status.clock.advance(by: 0.2)
        XCTAssertNil(status.controller.live)
    }

    func testQueuedWordsWaitForTheStartAppUntilOneTypes() async {
        let status = StatusHarness()
        await status.receive(Events.dictation(.recording))
        await status.receive(Events.dictation(.segmentQueued))
        XCTAssertEqual(status.shown?.label, "waiting")

        await status.receive(Events.dictation(.segmentDelivered))
        XCTAssertNil(status.shown?.label)
        XCTAssertEqual(status.controller.live, .recording(since: status.clock.now))
    }

    func testAChatClaimedAfterItShowedLeavesThePillWithItsReply() async {
        let status = StatusHarness()
        await status.receive(Events.chat(.working, ticket: 4))
        XCTAssertEqual(status.shown?.label, "thinking")

        // The palette learns it owns the ticket only after the pill showed it.
        status.controller.skips = { $0 == 4 }
        await status.receive(Events.chat(.replied, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }

    func testAChatSomethingElseShowsNeverReachesThePill() async {
        let status = StatusHarness()
        status.controller.skips = { $0 == 4 }
        await status.receive(Events.chat(.working, ticket: 4))
        XCTAssertNil(status.controller.live)
        XCTAssertNil(status.shown)
    }
}
