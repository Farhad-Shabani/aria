import XCTest

@testable import Aria

final class MenuBarStateTests: XCTestCase {
    private let epoch = Date(timeIntervalSince1970: 1_000)

    private func state(
        _ daemon: DaemonState = .running, pill: PillState? = nil, isSystemTranscriptionRunning: Bool = false,
        didSystemTranscriptionFail: Bool = false, isUpdateAvailable: Bool = false
    ) -> MenuBarState {
        MenuBarState(
            daemon: daemon, pill: pill, isSystemTranscriptionRunning: isSystemTranscriptionRunning,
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
        XCTAssertEqual(state(isSystemTranscriptionRunning: true), .transcribingSystemAudio)
        XCTAssertEqual(state(isSystemTranscriptionRunning: true, isUpdateAvailable: true), .transcribingSystemAudio)
        XCTAssertEqual(state(pill: .cancelled, isSystemTranscriptionRunning: true), .transcribingSystemAudio)
    }

    func testAPressAndAStoppedDaemonOutrankASystemTranscription() {
        XCTAssertEqual(state(pill: .recording(since: epoch), isSystemTranscriptionRunning: true), .listening)
        XCTAssertEqual(state(.stopped, isSystemTranscriptionRunning: true), .stopped)
    }

    func testAWaitingUpdateShowsOnlyWhenIdle() {
        XCTAssertEqual(state(isUpdateAvailable: true), .updateAvailable)
        XCTAssertEqual(state(pill: .cancelled, isUpdateAvailable: true), .updateAvailable)
        XCTAssertEqual(state(pill: .recording(since: epoch), isUpdateAvailable: true), .listening)
        XCTAssertEqual(state(pill: .failed("Dictation failed"), isUpdateAvailable: true), .attention)
        XCTAssertEqual(state(.stopped, isUpdateAvailable: true), .stopped)
    }
}
