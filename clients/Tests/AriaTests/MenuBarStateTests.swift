import XCTest

@testable import Aria

final class MenuBarStateTests: XCTestCase {
    private let epoch = Date(timeIntervalSince1970: 1_000)

    private func state(
        _ daemon: DaemonState = .running, pill: PillState? = nil,
        systemTranscription: SystemTranscriptionStatus.Activity? = nil,
        didSystemTranscriptionFail: Bool = false, isUpdateAvailable: Bool = false
    ) -> MenuBarState {
        MenuBarState(
            daemon: daemon, pill: pill, systemTranscription: systemTranscription,
            didSystemTranscriptionFail: didSystemTranscriptionFail, isUpdateAvailable: isUpdateAvailable)
    }

    func testTheDaemonComesFirst() {
        XCTAssertEqual(state(.stopped, pill: .recording(since: epoch)), .stopped)
        XCTAssertEqual(state(.working, pill: .recording(since: epoch)), .switching)
    }

    func testARunningDaemonFollowsThePill() {
        XCTAssertEqual(state(pill: .recording(since: epoch)), .listening)
        XCTAssertEqual(state(pill: .transcribing), .working)
        XCTAssertEqual(state(pill: .delivering), .working)
        XCTAssertEqual(state(pill: .asking("reading", since: epoch)), .working)
        XCTAssertEqual(state(pill: .delivered(.inserted, words: 3)), .done)
        XCTAssertEqual(state(pill: .delivered(.copied, words: 3)), .done)
        XCTAssertEqual(state(pill: .replied(copied: false)), .done)
        XCTAssertEqual(state(pill: .undone), .done)
    }

    func testAFailureNeedsThePerson() {
        XCTAssertEqual(state(pill: .failed("couldn’t dictate")), .attention)
        XCTAssertEqual(state(pill: .noSpeech), .attention)
        XCTAssertEqual(state(pill: .noReply), .attention)
        XCTAssertEqual(state(didSystemTranscriptionFail: true, isUpdateAvailable: true), .attention)
        XCTAssertEqual(state(pill: .recording(since: epoch), didSystemTranscriptionFail: true), .listening)
    }

    func testIdleIsReady() {
        XCTAssertEqual(state(), .ready)
        XCTAssertEqual(state(pill: .cancelled), .ready)
        XCTAssertEqual(state(pill: .undoRefused), .ready)
        XCTAssertEqual(state(pill: .interrupted), .ready)
        XCTAssertEqual(state(pill: .excluded("Slack")), .ready)
    }

    func testASystemTranscriptionOutranksAnIdleMark() {
        XCTAssertEqual(state(systemTranscription: .hearing), .systemTranscription(.hearing))
        XCTAssertEqual(state(systemTranscription: .hearing, isUpdateAvailable: true), .systemTranscription(.hearing))
        XCTAssertEqual(state(pill: .cancelled, systemTranscription: .hearing), .systemTranscription(.hearing))
    }

    @MainActor
    func testAHeldTranscriptionNeverLooksLikeOneThatRecords() throws {
        func pixels(_ activity: SystemTranscriptionStatus.Activity) throws -> Data {
            try XCTUnwrap(MenuBarMark.image(state(systemTranscription: activity)).tiffRepresentation)
        }
        let recording = try [pixels(.hearing), pixels(.asking(isHearing: true))]
        for held in try [pixels(.paused), pixels(.asking(isHearing: false))] {
            XCTAssertFalse(recording.contains(held))
        }
        XCTAssertNotEqual(recording[0], recording[1], "a question shows")
        XCTAssertNotEqual(
            state(systemTranscription: .asking(isHearing: true)).accessibilityLabel,
            state(systemTranscription: .asking(isHearing: false)).accessibilityLabel)
        XCTAssertEqual(state(systemTranscription: .finishing), .working)
    }

    func testAPressAndAStoppedDaemonOutrankASystemTranscription() {
        XCTAssertEqual(state(pill: .recording(since: epoch), systemTranscription: .hearing), .listening)
        XCTAssertEqual(state(.stopped, systemTranscription: .hearing), .stopped)
    }

    func testAWaitingUpdateShowsOnlyWhenIdle() {
        XCTAssertEqual(state(isUpdateAvailable: true), .updateAvailable)
        XCTAssertEqual(state(pill: .cancelled, isUpdateAvailable: true), .updateAvailable)
        XCTAssertEqual(state(pill: .recording(since: epoch), isUpdateAvailable: true), .listening)
        XCTAssertEqual(state(pill: .failed("Dictation failed"), isUpdateAvailable: true), .attention)
        XCTAssertEqual(state(.stopped, isUpdateAvailable: true), .stopped)
    }
}
