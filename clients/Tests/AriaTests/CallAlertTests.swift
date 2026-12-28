import XCTest

@testable import Aria

@MainActor
final class CallAlertTests: XCTestCase {
    private let zoom = CallAlert(id: 7, appName: "Zoom")
    private let faceTime = CallAlert(id: 8, appName: "FaceTime")

    private func snapshot(
        _ alert: CallAlert? = nil
    ) -> SystemTranscriptionSnapshot {
        .init(
            isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: nil, callAlert: alert)
    }

    private func status(
        turnOff: @escaping @Sendable (UInt32) async throws -> Bool = { _ in true }
    ) -> SystemTranscriptionStatus {
        let idle = snapshot()
        return SystemTranscriptionStatus.stub(readStatus: { idle }, sessionRequests: .stub(turnOffCallAlerts: turnOff))
    }

    func testAReadTellsTheAlertAndALaterReadTakesItBack() async {
        let daemon = Daemon(snapshot(zoom))
        let status = SystemTranscriptionStatus.stub(readStatus: { await daemon.answer })
        await status.catchUp()
        XCTAssertEqual(status.callAlert, zoom)

        daemon.answer = snapshot()
        await status.catchUp()
        XCTAssertNil(status.callAlert)
    }

    func testAnAlertNamesTheCallByItsWebsiteAndTheChoiceByItsApp() {
        var wire = Aria_Daemon_V1_CallAlert.with {
            $0.id = 7
            $0.appName = "Brave Browser"
        }
        XCTAssertEqual(CallAlert(wire).callTitle, "Brave Browser call", "an older daemon names only the app")

        wire.callName = "Google Meet"
        let alert = CallAlert(wire)
        XCTAssertEqual(alert.callTitle, "Google Meet call")
        XCTAssertEqual(alert.transcribeTitle, "Transcribe Google Meet")
        XCTAssertEqual(alert.turnOffTitle, "Don’t Offer for Brave Browser")
    }

    func testAnAlertDuringAReadWinsOverTheRead() async {
        let reading = Gate()
        let stale = snapshot()
        let status = SystemTranscriptionStatus.stub(readStatus: {
            await reading.wait()
            return stale
        })
        let read = Task { await status.catchUp() }
        await reading.reached()

        status.hear(zoom)
        reading.open()
        await read.value

        XCTAssertEqual(status.callAlert, zoom)
    }

    func testTheAlertIsGoneWhileASessionRuns() {
        let status = status()
        status.hear(zoom)
        XCTAssertEqual(status.callAlert, zoom)

        status.handle(.with { $0.stage = .started })
        XCTAssertNil(status.callAlert)
        status.hear(faceTime)
        XCTAssertNil(status.callAlert)
    }

    func testTheAlertGoesWithTheStream() {
        let status = status()
        status.hear(zoom)
        status.handle(nil)
        XCTAssertNil(status.callAlert)
    }

    func testACallThatIsOverStartsNothingAndSaysSo() async {
        let idle = snapshot()
        let status = SystemTranscriptionStatus.stub(
            readStatus: { idle }, startSession: { _ in throw DaemonFailure.refused(.sessionChanged) })
        status.hear(zoom)

        await status.start(answering: zoom)

        XCTAssertFalse(status.isRunning)
        XCTAssertFalse(status.didFailToStart)
        XCTAssertEqual(status.requestFailure, "That call is over, so Aria didn’t start.")
        XCTAssertNil(status.callAlert)

        status.hear(faceTime)
        XCTAssertNil(status.requestFailure, "it would speak of the new call")
    }

    func testAChoiceThatIsNotSavedSaysHowLongItHolds() async {
        let status = status { _ in false }
        status.hear(zoom)

        await status.turnOffCallAlerts(for: zoom)

        XCTAssertNil(status.callAlert)
        XCTAssertEqual(status.requestFailure, "Aria can’t save this for Zoom, so it holds until Aria restarts.")
        status.dismissFailures()
        XCTAssertNil(status.requestFailure)
    }

    func testAnAppThatCouldNotBeTurnedOffSaysSoOnlyWhileItsAlertStands() async {
        for next in [faceTime, nil] {
            let status = status { _ in throw DaemonFailure.other }
            status.hear(zoom)

            await status.turnOffCallAlerts(for: zoom)

            XCTAssertEqual(status.callAlert, zoom)
            XCTAssertEqual(status.requestFailure, "Aria couldn’t turn this off for Zoom. Try again.")
            XCTAssertEqual(status.requests, [])
            status.hear(next)
            XCTAssertNil(status.requestFailure)
        }
    }

    func testAnAlertTheDaemonNoLongerKnowsIsTurnedOffInSettings() async {
        let status = status { _ in throw DaemonFailure.refused(.sessionChanged) }
        status.hear(zoom)

        await status.turnOffCallAlerts(for: zoom)
        status.hear(nil)

        XCTAssertEqual(
            status.requestFailure, "Aria couldn’t turn this off for Zoom. You can do that in Settings > Apps.")
    }
}

@MainActor
private final class Daemon {
    var answer: SystemTranscriptionSnapshot

    init(_ answer: SystemTranscriptionSnapshot) { self.answer = answer }
}
