import Combine
import XCTest

@testable import Aria

@MainActor
final class SystemTranscriptionStatusTests: XCTestCase {
    private struct Unreachable: Error {}

    private func event(
        _ stage: Aria_Daemon_V1_SystemTranscriptionStage, of session: String = ""
    ) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var event = Aria_Daemon_V1_SystemTranscriptionEvent()
        event.stage = stage
        event.sessionID = session
        return event
    }

    func testAStartedSessionIsRunningUntilItEnds() {
        for ending in [Aria_Daemon_V1_SystemTranscriptionStage.stopped, .failed] {
            let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
            status.handle(event(.started))
            XCTAssertTrue(status.isRunning)
            status.handle(event(ending))
            XCTAssertFalse(status.isRunning)
        }
    }

    func testAnEndedSessionFallsSilent() {
        for ending in [Aria_Daemon_V1_SystemTranscriptionStage.stopped, .failed] {
            let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
            status.handle(event(.started))
            status.hear(level: 0.8)
            XCTAssertEqual(status.level.value, 0.8)
            status.handle(event(ending))
            XCTAssertEqual(status.level.value, 0)
        }
    }

    func testARevisionBeforeAnySegmentLeavesTheClockToTheSegment() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        let now = Date(timeIntervalSince1970: 10_000)
        status.handle(event(.linesRevised), now: now)
        var segment = event(.segmentTranscribed)
        segment.offset = .init(seconds: 2_400)
        status.handle(segment, now: now)

        XCTAssertEqual(status.startedAt, now.addingTimeInterval(-2_400))
    }

    func testALevelShowsASessionThatStartedBeforeAriaOpened() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        status.hear(level: 0.4)
        XCTAssertTrue(status.isRunning)
        XCTAssertEqual(status.level.value, 0.4)
    }

    func testALevelDuringASessionPublishesNothing() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running })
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
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle }, stopSession: {})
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
        let status = SystemTranscriptionStatus.stub(readStatus: {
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
        let status = SystemTranscriptionStatus.stub(readStatus: {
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
        let status = SystemTranscriptionStatus.stub(readStatus: { throw Unreachable() })
        status.handle(event(.started))
        await status.catchUp()
        XCTAssertTrue(status.isRunning)
    }

    func testStoppingEndsTheSession() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running }, stopSession: {})
        status.handle(event(.started))
        await status.stop()
        XCTAssertFalse(status.isRunning)
        XCTAssertFalse(status.didFailToStop)
        XCTAssertFalse(status.isStopping)
    }

    func testAStopErrorFromASessionThatEndedIsNotAFailedStop() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        XCTAssertFalse(status.isRunning)
        XCTAssertFalse(status.didFailToStop)
    }

    func testASessionThatOutlivesAStopErrorIsAFailedStop() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        XCTAssertTrue(status.isRunning)
        XCTAssertTrue(status.didFailToStop)
    }

    func testANewSessionClearsAnEarlierFailedStop() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running }, stopSession: { throw Unreachable() })
        status.handle(event(.started))
        await status.stop()
        status.handle(event(.stopped))
        status.handle(event(.started))
        XCTAssertFalse(status.didFailToStop)
    }

    func testALateStopLeavesANewerSessionAlone() async {
        for fails in [false, true] {
            let oldStop = Gate()
            let newStop = Gate()
            let stops = AsyncStream<Gate>.makeStream()
            stops.continuation.yield(oldStop)
            stops.continuation.yield(newStop)
            let status = SystemTranscriptionStatus.stub(
                readStatus: { .running },
                stopSession: {
                    var gates = stops.stream.makeAsyncIterator()
                    let gate = await gates.next()
                    await gate?.wait()
                    if fails { throw Unreachable() }
                })
            status.handle(event(.started, of: "old"))
            let stoppingOld = Task { await status.stop() }
            await oldStop.reached()
            // A late Started of the same session doesn't count as a newer one.
            status.handle(event(.started, of: "old"))
            XCTAssertTrue(status.isStopping)

            status.handle(event(.stopped, of: "old"))
            status.handle(event(.started, of: "new"))
            XCTAssertFalse(status.isStopping)
            let stoppingNew = Task { await status.stop() }
            await newStop.reached()
            oldStop.open()
            await stoppingOld.value

            XCTAssertTrue(status.isRunning)
            XCTAssertTrue(status.isStopping, "the newer session's own stop still runs")
            XCTAssertFalse(status.didFailToStop)
            status.hear(level: 0.5)
            XCTAssertEqual(status.level.value, 0.5)
            newStop.open()
            await stoppingNew.value
            XCTAssertEqual(status.isRunning, fails)
        }
    }

    func testTheLastWordsOfAnEarlierSessionLeaveTheOneThatRunsAlone() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running })
        let said = { [self] (words: String, session: String) in
            var line = event(.segmentTranscribed, of: session)
            line.text = words
            return line
        }
        status.handle(event(.started, of: "old"))
        status.handle(event(.started, of: "new"))
        status.handle(said("Mine.", "new"))
        status.handle(said("Late.", "old"))
        status.handle(event(.failed, of: "old"))

        XCTAssertTrue(status.isRunning)
        XCTAssertNil(status.failure)
        XCTAssertEqual(status.transcript.lines.map(\.text), ["Mine."])
        status.handle(event(.stopped, of: "new"))
        status.handle(said("Later still.", "old"))
        XCTAssertFalse(status.isRunning)
    }

    func testANewStreamCanTellOfAnotherSessionWhoseStartWasMissed() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .running })
        let said = { [self] (words: String, session: String) in
            var line = event(.segmentTranscribed, of: session)
            line.text = words
            return line
        }
        status.handle(event(.started, of: "old"))
        status.handle(said("Earlier.", "old"))
        status.handle(nil)
        status.handle(said("Mine.", "new"))
        status.handle(said("Late.", "old"))

        XCTAssertTrue(status.isRunning)
        XCTAssertEqual(status.transcript.lines.map(\.text), ["Mine."])
    }

    func testWhatIsLeftInTheStreamOfAStoppedSessionShowsNothing() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle }, stopSession: {})
        status.handle(event(.started, of: "call"))
        await status.stop()
        for stage in [Aria_Daemon_V1_SystemTranscriptionStage.started, .segmentTranscribed] {
            status.handle(event(stage, of: "call"))
            XCTAssertFalse(status.isRunning)
        }
        status.handle(event(.started, of: "next"))
        XCTAssertTrue(status.isRunning)
    }

    func testReconcilingClearsASessionThatEndedWithoutAStage() async {
        let daemon = ScriptedDaemon(reads: [.running, .idle])
        let status = reconciled(by: daemon)
        status.startReconciling()
        await settled { daemon.readCount >= 2 && !status.isRunning }
        XCTAssertFalse(status.isRunning)
        status.handle(nil)
    }

    func testALostStreamWithNoSessionStopsReconciling() async {
        let daemon = ScriptedDaemon(reads: [.idle])
        let status = reconciled(by: daemon)
        status.startReconciling()
        await settled { daemon.readCount >= 1 }
        status.handle(nil)
        let readsWhenLost = daemon.readCount

        try? await Task.sleep(for: .milliseconds(50))

        XCTAssertLessThanOrEqual(daemon.readCount, readsWhenLost + 1)
    }

    func testALostStreamStillShowsASessionTheDaemonRuns() async {
        let status = reconciled(by: ScriptedDaemon(reads: [.running]))
        status.handle(event(.started))

        status.handle(nil)
        XCTAssertFalse(status.isRunning)

        await settled { status.isRunning }
        XCTAssertTrue(status.isRunning)
        XCTAssertNil(status.failure)
    }

    private func reconciled(by daemon: ScriptedDaemon) -> SystemTranscriptionStatus {
        SystemTranscriptionStatus.stub(readStatus: { daemon.read() }, reconcileInterval: .milliseconds(1))
    }

    func testAnAcceptedStartRunsAndARefusedOneSaysSo() async {
        let started = SystemTranscriptionStatus.stub(
            readStatus: { .idle }, startSession: { _ in .init(isUnlabeled: true) })
        await started.start()
        XCTAssertTrue(started.isRunning)
        XCTAssertTrue(started.isUnlabeled, "Start's reply says so before STARTED arrives")
        XCTAssertFalse(started.didFailToStart)

        let refused = SystemTranscriptionStatus.stub(readStatus: { .idle }, startSession: { _ in throw Unreachable() })
        await refused.start()
        XCTAssertFalse(refused.isRunning)
        XCTAssertTrue(refused.didFailToStart)
        XCTAssertFalse(refused.isStarting)

        let late = SystemTranscriptionStatus.stub(readStatus: { .running }, startSession: { _ in throw Unreachable() })
        await late.start()
        XCTAssertTrue(late.isRunning)
        XCTAssertFalse(late.didFailToStart, "the daemon began it after the call gave up")

        refused.handle(event(.started))
        XCTAssertFalse(refused.didFailToStart)
    }

    func testAStartedSessionNamesItsFile() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        var started = event(.started)
        started.transcriptPath = "/tmp/standup.txt"
        status.handle(started)
        XCTAssertEqual(status.transcriptFile, URL(filePath: "/tmp/standup.txt"))
    }

    func testOnlyASessionStartedWithoutTheSpeakerModelIsUnlabeled() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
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
        let unlabeled = SystemTranscriptionStatus.stub(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: true, ending: nil)
        })
        await unlabeled.catchUp()
        XCTAssertTrue(unlabeled.isUnlabeled, "its STARTED went out before Aria listened")

        var missing = event(.started)
        missing.speakerModelMissing = true
        let labeled = SystemTranscriptionStatus.stub(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: false, ending: nil)
        })
        labeled.handle(missing)
        labeled.handle(nil)
        await labeled.catchUp()
        XCTAssertFalse(labeled.isUnlabeled, "the session after a dropped stream has the model")
    }

    func testAReadNamesTheFileOfASessionJoinedLate() async {
        let file = URL(filePath: "/tmp/standup.txt")
        let status = SystemTranscriptionStatus.stub(readStatus: {
            .init(isRunning: true, transcriptFile: file, isUnlabeled: false, ending: nil)
        })
        await status.catchUp()
        XCTAssertEqual(status.transcriptFile, file)
    }

    func testAReadThatKnowsNoSessionKeepsTheLastFile() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        var stopped = event(.stopped)
        stopped.transcriptPath = "/tmp/standup.txt"
        status.handle(event(.started))
        status.handle(stopped)
        await status.catchUp()
        XCTAssertEqual(status.transcriptFile, URL(filePath: "/tmp/standup.txt"))
    }

    func testASessionThatKeptNoFileNamesNone() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        var started = event(.started)
        started.transcriptPath = "/tmp/standup.txt"
        status.handle(started)
        status.handle(event(.stopped))
        XCTAssertNil(status.transcriptFile, "no transcript text remains, so its file is gone")
    }

    private func failed(_ code: Aria_Daemon_V1_ErrorCode) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        var failed = event(.failed)
        failed.errorCode = code
        return failed
    }

    func testAFailedSessionSaysSoUntilTheNextRuns() {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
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
        let status = SystemTranscriptionStatus.stub(readStatus: { denied })
        await status.catchUp()
        XCTAssertEqual(status.failure, .permissionDenied, "its FAILED went out before Aria listened")

        status.dismissFailures()
        await status.catchUp()
        XCTAssertNil(status.failure, "dismissed")
    }

    func testAReadWithNoCodeKeepsTheStreamsReason() async {
        let uncoded = ended(.unspecified)
        let status = SystemTranscriptionStatus.stub(readStatus: { uncoded })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionPermissionDenied))

        await status.catchUp()

        XCTAssertEqual(status.failure, .permissionDenied)
    }

    func testALaterSessionsFailureShowsAfterAnEarlierOneWasDismissed() async {
        let denied = ended(.systemTranscriptionPermissionDenied)
        let status = SystemTranscriptionStatus.stub(readStatus: { denied })
        status.handle(event(.started))
        status.handle(failed(.systemTranscriptionCaptureFailed))
        status.dismissFailures()
        status.handle(nil)

        await status.catchUp()

        XCTAssertEqual(status.failure, .permissionDenied, "it ran and failed while the stream was down")
    }

    func testASessionTheDaemonLostShowsOnce() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { .idle })
        status.handle(event(.started))
        status.handle(nil)
        XCTAssertNil(status.failure, "the session can still be running")
        status.handle(nil)

        await status.catchUp()
        XCTAssertEqual(status.failure, .lost)

        status.dismissFailures()
        await status.catchUp()
        XCTAssertNil(status.failure)
    }

    func testASessionIsLostAtOnceWhenItsDaemonStaysDown() async {
        let status = SystemTranscriptionStatus.stub(readStatus: { throw DaemonFailure.unavailable })
        status.handle(event(.started))

        status.handle(nil)

        await settled { status.failure != nil }
        XCTAssertEqual(status.failure, .lost, "no other stream opens to say so")
    }

    func testAStopAskedForHereIsNeverALostSession() async {
        let stopping = AsyncStream<Void>.makeStream()
        let finishing = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus.stub(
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
        let status = SystemTranscriptionStatus.stub(readStatus: { throw DaemonFailure.unavailable })
        status.isAriaTurnedOff = { poller.isTurnedOff }
        status.handle(event(.started))

        await poller.toggle()
        status.handle(nil)
        await status.catchUp()

        XCTAssertFalse(status.isRunning)
        XCTAssertNil(status.failure)
    }

    func testASessionThatOutlivesTheStreamIsNotLost() async {
        let daemon = ScriptedDaemon(reads: [.running, .idle])
        let status = SystemTranscriptionStatus.stub(readStatus: { daemon.read() })
        status.handle(event(.started))
        status.handle(nil)

        await status.catchUp()
        XCTAssertTrue(status.isRunning)
        await status.catchUp()

        XCTAssertNil(status.failure, "it stopped as asked, and the read came before the stage")
    }

    func testAFailureThatBeatsStartsReplyStands() async {
        let replying = AsyncStream<Void>.makeStream()
        let starting = AsyncStream<Void>.makeStream()
        let status = SystemTranscriptionStatus.stub(
            readStatus: { .idle },
            startSession: { _ in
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
        let status = SystemTranscriptionStatus.stub(readStatus: { .running })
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
    private var reads: [SystemTranscriptionSnapshot]
    private var reachedCount = 0

    init(reads: [SystemTranscriptionSnapshot]) {
        self.reads = reads
    }

    var readCount: Int {
        lock.withLock { reachedCount }
    }

    func read() -> SystemTranscriptionSnapshot {
        lock.withLock {
            reachedCount += 1
            return reads.count > 1 ? reads.removeFirst() : reads[0]
        }
    }
}
