import Combine
import XCTest

@testable import Aria

@MainActor
final class SystemTranscriptionStatusTests: XCTestCase {
    private struct Unreachable: Error {}

    private func event(_ stage: Aria_Daemon_V1_SystemTranscriptionStage) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var event = Aria_Daemon_V1_SystemTranscriptionEvent()
        event.stage = stage
        return event
    }

    func testAStartedSessionIsRunningUntilItEnds() {
        for ending in [Aria_Daemon_V1_SystemTranscriptionStage.stopped, .failed] {
            let status = SystemTranscriptionStatus(readStatus: { .idle })
            status.handle(event(.started))
            XCTAssertTrue(status.isRunning)
            status.handle(event(ending))
            XCTAssertFalse(status.isRunning)
        }
    }

    func testAnEndedSessionFallsSilent() {
        for ending in [Aria_Daemon_V1_SystemTranscriptionStage.stopped, .failed] {
            let status = SystemTranscriptionStatus(readStatus: { .idle })
            status.handle(event(.started))
            status.hear(level: 0.8)
            XCTAssertEqual(status.level.value, 0.8)
            status.handle(event(ending))
            XCTAssertEqual(status.level.value, 0)
        }
    }

    func testARevisionBeforeAnySegmentLeavesTheClockToTheSegment() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        let now = Date(timeIntervalSince1970: 10_000)
        status.handle(event(.linesRevised), now: now)
        var segment = event(.segmentTranscribed)
        segment.offset = .init(seconds: 2_400)
        status.handle(segment, now: now)

        XCTAssertEqual(status.startedAt, now.addingTimeInterval(-2_400))
    }

    func testALevelShowsASessionThatStartedBeforeAriaOpened() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        status.hear(level: 0.4)
        XCTAssertTrue(status.isRunning)
        XCTAssertEqual(status.level.value, 0.4)
    }

    func testALevelDuringASessionPublishesNothing() {
        let status = SystemTranscriptionStatus(readStatus: { .running })
        status.handle(event(.started))
        var published = 0
        let watching = status.objectWillChange.sink { published += 1 }
        status.hear(level: 0.3)
        status.hear(level: 0.6)
        XCTAssertEqual(published, 0)
        XCTAssertEqual(status.level.value, 0.6)
        watching.cancel()
    }

    func testALevelLateForAStoppedSessionLeavesItStopped() async {
        let status = SystemTranscriptionStatus(readStatus: { .idle }, stopSession: {})
        status.handle(event(.started))
        await status.stop()
        status.hear(level: 0.5)
        XCTAssertFalse(status.isRunning)
        XCTAssertEqual(status.level.value, 0)
        status.handle(event(.started))
        status.hear(level: 0.5)
        XCTAssertEqual(status.level.value, 0.5)
    }

    func testALevelDuringAReadKeepsTheRead() async {
        let reading = AsyncStream<Void>.makeStream()
        let finishing = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus(readStatus: {
            reading.continuation.yield()
            for await _ in finishing.stream { break }
            return .idle
        })
        status.handle(event(.started))

        async let caughtUp: Void = status.catchUp()
        for await _ in reading.stream { break }
        status.hear(level: 0.5)
        finishing.continuation.yield()
        await caughtUp

        XCTAssertFalse(status.isRunning)
    }

    func testAStageDuringAReadWinsOverTheRead() async {
        let reading = AsyncStream<Void>.makeStream()
        let finishing = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus(readStatus: {
            reading.continuation.yield()
            for await _ in finishing.stream { break }
            return .idle
        })

        async let caughtUp: Void = status.catchUp()
        for await _ in reading.stream { break }
        status.handle(event(.started))
        finishing.continuation.yield()
        await caughtUp

        XCTAssertTrue(status.isRunning)
    }

    func testAFailedReadLeavesTheStateAlone() async {
        let status = SystemTranscriptionStatus(readStatus: { throw Unreachable() })
        status.handle(event(.started))
        await status.catchUp()
        XCTAssertTrue(status.isRunning)
    }

    func testStoppingEndsTheSession() async {
        let status = SystemTranscriptionStatus(readStatus: { .running }, stopSession: {})
        status.handle(event(.started))
        await status.stop()
        XCTAssertFalse(status.isRunning)
        XCTAssertFalse(status.didFailToStop)
        XCTAssertFalse(status.isStopping)
    }

    func testAStopErrorFromASessionThatEndedIsNotAFailedStop() async {
        let status = SystemTranscriptionStatus(readStatus: { .idle }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        XCTAssertFalse(status.isRunning)
        XCTAssertFalse(status.didFailToStop)
    }

    func testASessionThatOutlivesAStopErrorIsAFailedStop() async {
        let status = SystemTranscriptionStatus(readStatus: { .running }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        XCTAssertTrue(status.isRunning)
        XCTAssertTrue(status.didFailToStop)
    }

    func testANewSessionClearsAnEarlierFailedStop() async {
        let status = SystemTranscriptionStatus(readStatus: { .running }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        status.handle(event(.stopped))
        status.handle(event(.started))
        XCTAssertFalse(status.didFailToStop)
    }

    func testReconcilingClearsASessionThatEndedWithoutAStage() async {
        let daemon = ScriptedDaemon(reads: [true, false])
        let status = reconciled(by: daemon)
        status.startReconciling()
        await settled { daemon.readCount >= 2 && !status.isRunning }
        XCTAssertFalse(status.isRunning)
        status.handle(nil)
    }

    func testALostStreamWithNoSessionStopsReconciling() async {
        let daemon = ScriptedDaemon(reads: [false])
        let status = reconciled(by: daemon)
        status.startReconciling()
        await settled { daemon.readCount >= 1 }
        status.handle(nil)
        let readsWhenLost = daemon.readCount

        try? await Task.sleep(for: .milliseconds(50))

        XCTAssertLessThanOrEqual(daemon.readCount, readsWhenLost + 1)
    }

    func testALostStreamStillShowsASessionTheDaemonRuns() async {
        let status = reconciled(by: ScriptedDaemon(reads: [true]))
        status.handle(event(.started))

        status.handle(nil)
        XCTAssertFalse(status.isRunning)

        await settled { status.isRunning }
        XCTAssertTrue(status.isRunning)
        XCTAssertNil(status.failure)
    }

    private func reconciled(by daemon: ScriptedDaemon) -> SystemTranscriptionStatus {
        SystemTranscriptionStatus(readStatus: { daemon.read() }, reconcileInterval: .milliseconds(1))
    }

    private func settled(_ condition: () -> Bool) async {
        for _ in 0..<500 where !condition() {
            try? await Task.sleep(for: .milliseconds(2))
        }
    }

    func testAnAcceptedStartRunsAndARefusedOneSaysSo() async {
        let started = SystemTranscriptionStatus(
            readStatus: { .idle }, startSession: { .init(isUnlabeled: true) })
        await started.start()
        XCTAssertTrue(started.isRunning)
        XCTAssertTrue(started.isUnlabeled, "Start's reply says so before STARTED arrives")
        XCTAssertFalse(started.didFailToStart)

        let refused = SystemTranscriptionStatus(readStatus: { .idle }, startSession: { throw Unreachable() })
        await refused.start()
        XCTAssertFalse(refused.isRunning)
        XCTAssertTrue(refused.didFailToStart)
        XCTAssertFalse(refused.isStarting)
    }

    func testAStartedSessionNamesItsFile() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        var started = event(.started)
        started.transcriptPath = "/tmp/standup.txt"
        status.handle(started)
        XCTAssertEqual(status.transcriptFile, URL(filePath: "/tmp/standup.txt"))
    }

    func testOnlyASessionStartedWithoutTheSpeakerModelIsUnlabeled() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        var unlabeled = event(.started)
        unlabeled.speakerModelMissing = true
        status.handle(unlabeled)
        XCTAssertTrue(status.isUnlabeled)
        status.handle(event(.stopped))
        status.handle(event(.started))
        XCTAssertFalse(status.isUnlabeled)
    }

    func testAReadTellsWhetherASessionJoinedLateIsUnlabeled() async {
        let file = URL(filePath: "/tmp/standup.txt")
        let unlabeled = SystemTranscriptionStatus(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: true, ending: nil)
        })
        await unlabeled.catchUp()
        XCTAssertTrue(unlabeled.isUnlabeled, "its STARTED went out before Aria listened")

        var missing = event(.started)
        missing.speakerModelMissing = true
        let labeled = SystemTranscriptionStatus(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: false, ending: nil)
        })
        labeled.handle(missing)
        labeled.handle(nil)
        await labeled.catchUp()
        XCTAssertFalse(labeled.isUnlabeled, "the session after a dropped stream has the model")
    }

    func testAReadNamesTheFileOfASessionJoinedLate() async {
        let file = URL(filePath: "/tmp/standup.txt")
        let status = SystemTranscriptionStatus(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: false, ending: nil)
        })
        await status.catchUp()
        XCTAssertEqual(status.transcriptFile, file)
    }

    func testAReadThatKnowsNoSessionKeepsTheLastFile() async {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        var stopped = event(.stopped)
        stopped.transcriptPath = "/tmp/standup.txt"
        status.handle(event(.started))
        status.handle(stopped)
        await status.catchUp()
        XCTAssertEqual(status.transcriptFile, URL(filePath: "/tmp/standup.txt"))
    }

    func testOnlyASessionThatStoppedItselfSaysSoUntilTheNextRuns() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        var autoStopped = event(.stopped)
        autoStopped.stopReason = .autoStop
        status.handle(event(.started))
        status.handle(autoStopped)
        XCTAssertTrue(status.wasAutoStopped)
        status.hear(level: 0.2)
        XCTAssertFalse(status.wasAutoStopped, "a session Aria joined by its levels")
        status.handle(event(.stopped))
        XCTAssertFalse(status.wasAutoStopped)
    }

    func testASessionThatKeptNoFileNamesNone() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        var started = event(.started)
        started.transcriptPath = "/tmp/standup.txt"
        status.handle(started)
        status.handle(event(.stopped))
        XCTAssertNil(status.transcriptFile, "it heard nothing, so its file is gone")
    }

    func testAReadOfASessionThatKeptNoFileNamesNone() async {
        let status = SystemTranscriptionStatus(readStatus: {
            .init(isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: .autoStopped)
        })
        var started = event(.started)
        started.transcriptPath = "/tmp/standup.txt"
        status.handle(started)
        status.handle(nil)
        await status.catchUp()
        XCTAssertNil(status.transcriptFile)
        XCTAssertTrue(status.wasAutoStopped)
    }

    func testAReadTellsThatTheLastSessionStoppedItself() async {
        let status = SystemTranscriptionStatus(readStatus: {
            .init(
                isRunning: false, transcriptFile: URL(filePath: "/tmp/standup.txt"), isUnlabeled: false,
                ending: .autoStopped)
        })
        await status.catchUp()
        XCTAssertTrue(status.wasAutoStopped, "its STOPPED went out before Aria listened")
    }

    private func failed(_ code: Aria_Daemon_V1_ErrorCode) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var failed = event(.failed)
        failed.errorCode = code
        return failed
    }

    func testAFailedSessionSaysSoUntilTheNextRuns() {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionCaptureFailed))
        XCTAssertEqual(status.failure, .other)

        status.handle(event(.started))
        XCTAssertNil(status.failure)
        status.handle(failed(.systemTranscriptionPermissionDenied))
        XCTAssertEqual(status.failure, .permissionDenied)
    }

    private func ended(_ code: Aria_Daemon_V1_ErrorCode) -> SystemTranscriptionSnapshot {
        .init(isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: .failed(code))
    }

    func testAReadReportsAFailureOnce() async {
        let denied = ended(.systemTranscriptionPermissionDenied)
        let status = SystemTranscriptionStatus(readStatus: { denied })
        await status.catchUp()
        XCTAssertEqual(status.failure, .permissionDenied, "its FAILED went out before Aria listened")

        status.dismissFailure()
        await status.catchUp()
        XCTAssertNil(status.failure, "dismissed")
    }

    func testAReadWithNoCodeKeepsTheStreamsReason() async {
        let uncoded = ended(.unspecified)
        let status = SystemTranscriptionStatus(readStatus: { uncoded })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionPermissionDenied))

        await status.catchUp()

        XCTAssertEqual(status.failure, .permissionDenied)
    }

    func testALaterSessionsFailureShowsAfterAnEarlierOneWasDismissed() async {
        let denied = ended(.systemTranscriptionPermissionDenied)
        let status = SystemTranscriptionStatus(readStatus: { denied })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionCaptureFailed))
        status.dismissFailure()
        status.handle(nil)

        await status.catchUp()

        XCTAssertEqual(status.failure, .permissionDenied, "it ran and failed while the stream was down")
    }

    func testASessionTheDaemonLostShowsOnce() async {
        let status = SystemTranscriptionStatus(readStatus: { .idle })
        status.handle(event(.started))
        status.handle(nil)
        XCTAssertNil(status.failure, "the session can still be running")
        status.handle(nil)

        await status.catchUp()
        XCTAssertEqual(status.failure, .lost)

        status.dismissFailure()
        await status.catchUp()
        XCTAssertNil(status.failure)
    }

    func testASessionIsLostAtOnceWhenItsDaemonStaysDown() async {
        let status = SystemTranscriptionStatus(readStatus: { throw DaemonFailure.unavailable })
        status.handle(event(.started))

        status.handle(nil)

        await settled { status.failure != nil }
        XCTAssertEqual(status.failure, .lost, "no other stream opens to say so")
    }

    func testAStopAskedForHereIsNeverALostSession() async {
        let stopping = AsyncStream<Void>.makeStream()
        let finishing = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus(
            readStatus: { .idle },
            stopSession: {
                stopping.continuation.yield()
                for await _ in finishing.stream { break }
            })
        status.handle(event(.started))

        async let stopped: Void = status.stop()
        for await _ in stopping.stream { break }
        status.handle(nil)
        finishing.continuation.yield()
        await stopped
        await status.catchUp()

        XCTAssertNil(status.failure)
    }

    func testTurningAriaOffIsNeverALostSession() async {
        let control = FakeDaemonControl()
        control.running = true
        let poller = StatusPoller(client: control, probeInterval: .milliseconds(1))
        await poller.pollOnce()
        let status = SystemTranscriptionStatus(readStatus: { throw DaemonFailure.unavailable })
        status.isAriaTurnedOff = { poller.isTurnedOff }
        status.handle(event(.started))

        await poller.toggle()
        status.handle(nil)
        await status.catchUp()

        XCTAssertFalse(status.isRunning)
        XCTAssertNil(status.failure)
    }

    func testASessionThatOutlivesTheStreamIsNotLost() async {
        let daemon = ScriptedDaemon(reads: [true, false])
        let status = SystemTranscriptionStatus(readStatus: { daemon.read() })
        status.handle(event(.started))
        status.handle(nil)

        await status.catchUp()
        XCTAssertTrue(status.isRunning)
        await status.catchUp()

        XCTAssertNil(status.failure, "it stopped as asked, and the read came before the stage")
    }

    func testALaterSessionsEndingReplacesAnEarlierFailure() async {
        let status = SystemTranscriptionStatus(readStatus: {
            .init(isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: .autoStopped)
        })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionCaptureFailed))
        status.handle(nil)

        await status.catchUp()

        XCTAssertNil(status.failure, "it ran and ended while the stream was down")
        XCTAssertTrue(status.wasAutoStopped)
    }

    func testAFailureThatBeatsStartsReplyStands() async {
        let replying = AsyncStream<Void>.makeStream()
        let starting = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus(
            readStatus: { .idle },
            startSession: {
                starting.continuation.yield()
                for await _ in replying.stream { break }
                return .init(isUnlabeled: false)
            })

        async let started: Void = status.start()
        for await _ in starting.stream { break }
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionPermissionDenied))
        replying.continuation.yield()
        await started

        XCTAssertFalse(status.isRunning)
        XCTAssertEqual(status.failure, .permissionDenied)
    }

    func testASessionJoinedLateDatesItsStartFromTheFirstOffset() {
        let status = SystemTranscriptionStatus(readStatus: { .running })
        let now = Date(timeIntervalSince1970: 1000)
        var segment = event(.segmentTranscribed)
        segment.offset = .init(seconds: 90)

        status.handle(segment, now: now)
        status.handle(segment, now: now.addingTimeInterval(5))

        XCTAssertEqual(status.startedAt, Date(timeIntervalSince1970: 910))
    }
}

extension SystemTranscriptionSnapshot {
    fileprivate static let idle = Self(
        isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: nil)
    fileprivate static let running = Self(
        isRunning: true, transcriptFile: nil, isUnlabeled: false, ending: nil)
}

/// Answers each read from a script, repeating the last answer once it runs out.
private final class ScriptedDaemon: @unchecked Sendable {
    // Every access holds `lock`.
    private let lock = NSLock()
    private var reads: [Bool]
    private var reachedCount = 0

    init(reads: [Bool]) {
        self.reads = reads
    }

    var readCount: Int {
        lock.withLock { reachedCount }
    }

    func read() -> SystemTranscriptionSnapshot {
        lock.withLock {
            reachedCount += 1
            let isRunning = reads.count > 1 ? reads.removeFirst() : reads[0]
            return isRunning ? .running : .idle
        }
    }
}
