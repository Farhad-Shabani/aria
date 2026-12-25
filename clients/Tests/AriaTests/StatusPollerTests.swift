import XCTest

@testable import Aria

final class FakeDaemonControl: DaemonControlling, @unchecked Sendable {
    var running = false
    var startError: Error?
    var stopError: Error?
    var retireError: Error?
    /// Probes that still see the daemon down after `start()` returns.
    var startLag = 0
    /// Probes that find the socket accepting and nobody answering.
    var silentProbes = 0
    /// Probes that still see the process alive after `stop()` returns.
    var exitLag = 0
    var ignoresStop = false
    var invalid: InvalidSettings?
    var missingSttModel = false
    var unpairedServer = false
    var checkError: Error?
    /// Runs once, as the next liveness answer is given, before the poller hears it.
    var duringLiveness: (@MainActor () async -> Void)?

    func invalidSettings() async throws -> InvalidSettings? {
        if let checkError { throw checkError }
        return invalid
    }

    func inspection() async throws -> Aria_Setup_V1_Inspection {
        .with {
            if missingSttModel {
                $0.defaults.sttEngineID = "parakeet"
                $0.models = [
                    .with {
                        $0.id = "parakeet"
                        $0.engineID = "parakeet"
                    }
                ]
                $0.missing = [
                    .with {
                        $0.kind = .model
                        $0.modelID = "parakeet"
                    }
                ]
            }
            if unpairedServer {
                $0.sttRunsOn = .server
                $0.missing.append(.with { $0.kind = .settings })
            }
        }
    }

    func retireLegacyService() async throws {
        if let error = retireError { throw error }
    }

    func isBackgroundItemOff() async -> Bool {
        if case DaemonProcessError.agentDisabled? = startError { true } else { false }
    }

    func liveness() async -> DaemonLiveness {
        let answer = nextLiveness()
        if let action = duringLiveness {
            duringLiveness = nil
            await action()
        }
        return answer
    }

    private func nextLiveness() -> DaemonLiveness {
        if silentProbes > 0 {
            silentProbes -= 1
            return .starting
        }
        if startLag > 0 {
            startLag -= 1
            return .notRunning
        }
        return running ? .ready : .notRunning
    }

    func hasExited() async -> Bool {
        if exitLag > 0 {
            exitLag -= 1
            return false
        }
        return !running
    }

    private(set) var calls: [String] = []

    func record(_ call: String) {
        calls.append(call)
    }

    func start() async throws {
        calls.append("start")
        if let error = startError { throw error }
        running = true
    }

    func stop() async throws {
        calls.append("stop")
        if let error = stopError { throw error }
        if !ignoresStop { running = false }
    }
}

@MainActor
final class StatusPollerTests: XCTestCase {
    private func poller(_ fake: FakeDaemonControl) -> StatusPoller {
        StatusPoller(client: fake, probeInterval: .milliseconds(1))
    }

    func testPollOnceReflectsRunningDaemon() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        XCTAssertEqual(poller.state, .running)
    }

    func testPollOnceReflectsStoppedDaemon() async {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        await poller.pollOnce()
        XCTAssertEqual(poller.state, .stopped)
    }

    func testToggleFromStoppedStartsDaemon() async {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        XCTAssertEqual(poller.state, .running)
        XCTAssertNil(poller.failure)
    }

    func testToggleWaitsForTheSocketBeforeRunning() async {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        await poller.pollOnce()
        fake.startLag = 2
        await poller.toggle()
        XCTAssertEqual(poller.state, .running)
        XCTAssertEqual(fake.startLag, 0)
    }

    func testToggleFromRunningStopsDaemon() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        XCTAssertEqual(poller.state, .stopped)
    }

    func testToggleStartFailureSurfacesErrorAndRepolls() async {
        let fake = FakeDaemonControl()
        fake.startError = DaemonProcessError.ariaBinaryMissing("/nope/bin/aria")
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        XCTAssertEqual(poller.state, .stopped)
        XCTAssertEqual(poller.failure, .start)
    }

    func testAStartStoppedByAnInvalidFileNamesItsLineAndNotTheGenericFailure() async {
        let fake = FakeDaemonControl()
        fake.startError = DaemonProcessError.commandFailed("boom")
        fake.invalid = InvalidSettings(line: 3)
        let poller = self.poller(fake)
        await poller.pollOnce()

        await poller.toggle()

        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))
        XCTAssertNil(poller.failure?.message, "Finish Setting Up Aria explains it")
    }

    func testADaemonThatNeverListensWithAnInvalidFileNamesTheFile() async {
        let fake = FakeDaemonControl()
        fake.startLag = 100
        fake.invalid = InvalidSettings(line: nil)
        let poller = self.poller(fake)
        await poller.pollOnce()

        await poller.toggle()

        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: nil))))
    }

    func testADaemonThatNeverListensWithoutItsSttModelSaysSo() async {
        let fake = FakeDaemonControl()
        fake.startLag = 100
        fake.missingSttModel = true
        let poller = self.poller(fake)
        await poller.pollOnce()

        await poller.toggle()

        XCTAssertEqual(poller.failure, .blocked(.sttModelMissing))
    }

    func testAnInvalidFileOutranksAMissingSttModel() async {
        let fake = FakeDaemonControl()
        fake.startLag = 100
        fake.invalid = InvalidSettings(line: 3)
        fake.missingSttModel = true
        let poller = self.poller(fake)
        await poller.pollOnce()

        await poller.toggle()

        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))
    }

    func testLoginItemsKeepsItsOwnMessageOverAnInvalidFile() async {
        let fake = FakeDaemonControl()
        fake.startError = DaemonProcessError.agentDisabled
        fake.invalid = InvalidSettings(line: 3)
        let poller = self.poller(fake)
        await poller.pollOnce()

        await poller.toggle()

        XCTAssertEqual(poller.failure, .blocked(.backgroundItemOff))
    }

    func testAStartThatOpensItsSocketAndThenExitsStillSaysWhy() async {
        let fake = FakeDaemonControl()
        fake.silentProbes = 2
        fake.startLag = 100
        fake.invalid = InvalidSettings(line: 3)
        let poller = self.poller(fake)

        await poller.toggle()

        XCTAssertEqual(poller.state, .stopped)
        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))
    }

    func testADaemonThatHangsWhileStartingCanStillBeTurnedOff() async {
        let fake = FakeDaemonControl()
        fake.silentProbes = 1000
        let poller = self.poller(fake)

        await poller.toggle()
        XCTAssertEqual(poller.state, .running)
        XCTAssertEqual(poller.failure, .unresponsive)

        await poller.toggle()
        XCTAssertEqual(fake.calls, ["start", "stop"])
    }

    func testASlowStartDropsItsFailureOnceItAnswers() async {
        let fake = FakeDaemonControl()
        fake.silentProbes = 1000
        let poller = self.poller(fake)
        await poller.toggle()
        fake.silentProbes = 0

        await poller.pollOnce()

        XCTAssertEqual(poller.state, .running)
        XCTAssertNil(poller.failure)
    }

    private func pollPastARestart(_ poller: StatusPoller) async {
        for _ in 0..<3 { await poller.pollOnce() }
    }

    func testARestartFromOutsideNeverSaysAriaStopped() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()

        for _ in 0..<2 {
            fake.running = false
            for _ in 0..<2 {
                await poller.pollOnce()
                XCTAssertEqual(poller.state, .stopped)
                XCTAssertNil(poller.failure)
            }
            fake.running = true
            await poller.pollOnce()
            XCTAssertEqual(poller.state, .running)
            XCTAssertNil(poller.failure)
        }
    }

    func testADaemonThatStoppedOnItsOwnSaysWhyAndStaysOffOnceFixed() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        fake.running = false
        fake.invalid = InvalidSettings(line: 3)

        await pollPastARestart(poller)
        XCTAssertEqual(poller.state, .stopped)
        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))

        fake.invalid = nil
        await poller.pollOnce()
        XCTAssertEqual(fake.calls, [], "`aria service stop` can have stopped it on purpose")
        XCTAssertEqual(poller.failure, .stopped)
    }

    func testADaemonThatStoppedForNoKnownReasonStillSaysSo() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        fake.running = false

        await pollPastARestart(poller)
        XCTAssertEqual(poller.failure, .stopped)
        XCTAssertNotNil(poller.failure?.message)

        fake.running = true
        await poller.pollOnce()
        XCTAssertNil(poller.failure)
    }

    func testADaemonThatIsSilentForAPollKeepsItsState() async {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        fake.silentProbes = 1
        await poller.pollOnce()
        XCTAssertEqual(poller.state, .stopped, "it hasn't finished starting")

        fake.running = true
        await poller.pollOnce()
        fake.silentProbes = 1
        await poller.pollOnce()
        XCTAssertEqual(poller.state, .running, "it is only busy")
    }

    func testAStartAskedForRunsOnceItsBlockerIsGone() async {
        let blockers: [(StartBlocker, block: (FakeDaemonControl) -> Void, fix: (FakeDaemonControl) -> Void)] = [
            (.backgroundItemOff, { $0.startError = DaemonProcessError.agentDisabled }, { $0.startError = nil }),
            (
                .settingsInvalid(InvalidSettings(line: 3)), { $0.invalid = InvalidSettings(line: 3) },
                { $0.invalid = nil }
            ),
            (.serverUnpaired, { $0.unpairedServer = true }, { $0.unpairedServer = false }),
            (.sttModelMissing, { $0.missingSttModel = true }, { $0.missingSttModel = false }),
        ]
        for (blocker, block, fix) in blockers {
            let fake = FakeDaemonControl()
            block(fake)
            fake.startLag = 100
            let poller = self.poller(fake)
            await poller.ensureRunning()
            XCTAssertEqual(poller.failure, .blocked(blocker))
            fake.running = false

            await poller.pollOnce()
            XCTAssertEqual(poller.failure, .blocked(blocker), "still blocked, so its step stays")
            XCTAssertEqual(fake.calls, ["start"])

            fix(fake)
            fake.startLag = 1
            await poller.pollOnce()
            XCTAssertEqual(poller.state, .running, "\(blocker)")
            XCTAssertNil(poller.failure)
        }
    }

    func testABlockedStartNamesTheNextLineAtFault() async {
        let fake = FakeDaemonControl()
        fake.startLag = 100
        fake.invalid = InvalidSettings(line: 3)
        let poller = self.poller(fake)
        await poller.toggle()
        fake.running = false
        fake.invalid = InvalidSettings(line: 7)

        await poller.pollOnce()

        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 7))))
    }

    func testABlockerFixedBeforeItsStartGivesUpStillRunsTheStart() async {
        let starts: [(StatusPoller) async -> Void] = [{ await $0.toggle() }, { try? await $0.restart() }]
        for start in starts {
            let fake = FakeDaemonControl()
            fake.invalid = InvalidSettings(line: 3)
            fake.startLag = 100
            fake.duringLiveness = { fake.invalid = nil }
            let poller = self.poller(fake)

            await start(poller)
            XCTAssertEqual(poller.state, .stopped)
            XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))

            fake.running = false
            fake.startLag = 0
            await poller.pollOnce()
            XCTAssertEqual(poller.state, .running)
            XCTAssertNil(poller.failure)
        }
    }

    func testACheckThatCannotRunKeepsTheStepAndTheStartAskedFor() async {
        let fake = FakeDaemonControl()
        fake.missingSttModel = true
        fake.startLag = 100
        let poller = self.poller(fake)
        await poller.ensureRunning()
        fake.running = false
        fake.checkError = DaemonProcessError.commandFailed("no such file")

        await poller.pollOnce()
        XCTAssertEqual(poller.failure, .blocked(.sttModelMissing))
        XCTAssertEqual(fake.calls, ["start"])

        fake.checkError = nil
        fake.missingSttModel = false
        fake.startLag = 1
        await poller.pollOnce()
        XCTAssertEqual(poller.state, .running)
    }

    func testATurnOffDoesNotSilenceADaemonStartedElsewhereLater() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        await poller.pollOnce()
        XCTAssertNil(poller.failure)

        fake.running = true
        await poller.pollOnce()
        fake.running = false
        await pollPastARestart(poller)

        XCTAssertEqual(poller.failure, .stopped)
    }

    func testATurnOffThatFailedDoesNotSilenceALaterStop() async {
        let fake = FakeDaemonControl()
        fake.running = true
        fake.stopError = DaemonProcessError.commandFailed("boom")
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        XCTAssertEqual(poller.failure, .stop)
        fake.running = false
        fake.invalid = InvalidSettings(line: 3)

        await pollPastARestart(poller)

        XCTAssertEqual(poller.failure, .blocked(.settingsInvalid(InvalidSettings(line: 3))))
    }

    func testAnAnswerOvertakenByATurnOffIsDropped() async {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        fake.duringLiveness = { await poller.toggle() }

        await poller.pollOnce()
        XCTAssertEqual(poller.state, .stopped)

        fake.invalid = InvalidSettings(line: 3)
        await poller.pollOnce()
        XCTAssertNil(poller.failure, "Aria was turned off, so nothing needs a reason")
        XCTAssertEqual(fake.calls, ["stop"])
    }

    func testToggleNamesTheFailedActionWithoutItsDetail() async {
        let fake = FakeDaemonControl()
        fake.running = true
        fake.stopError = DaemonProcessError.commandFailed("launchctl kill exited with 3: No such process")
        let poller = self.poller(fake)
        await poller.pollOnce()
        await poller.toggle()
        XCTAssertEqual(poller.failure, .stop)
        XCTAssertFalse(poller.failure?.message?.contains("launchctl") ?? true)
    }

    func testToggleReportsADaemonThatNeverListens() async {
        let fake = FakeDaemonControl()
        fake.startLag = 100
        let poller = self.poller(fake)
        await poller.toggle()
        XCTAssertEqual(poller.failure, .unresponsive)
    }

    func testToggleClearsPreviousError() async {
        let fake = FakeDaemonControl()
        fake.startError = DaemonProcessError.commandFailed("boom")
        let poller = self.poller(fake)
        await poller.toggle()
        XCTAssertNotNil(poller.failure)
        fake.startError = nil
        await poller.toggle()
        XCTAssertNil(poller.failure)
        XCTAssertEqual(poller.state, .running)
    }

    func testEnsureRunningStartsAStoppedDaemon() async {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        await poller.ensureRunning()
        XCTAssertTrue(fake.running)
        XCTAssertEqual(poller.state, .running)
    }

    func testEnsureRunningLeavesARunningDaemonAlone() async {
        let fake = FakeDaemonControl()
        fake.running = true
        fake.startError = DaemonProcessError.commandFailed("must not start")
        let poller = self.poller(fake)
        await poller.ensureRunning()
        XCTAssertNil(poller.failure)
        XCTAssertEqual(poller.state, .running)
    }

    func testEnsureRunningStartsNothingAfterAFailedRetirement() async {
        let fake = FakeDaemonControl()
        fake.retireError = DaemonProcessError.commandFailed("uninstall failed")
        let poller = self.poller(fake)
        await poller.ensureRunning()
        XCTAssertEqual(poller.failure, .start)
        XCTAssertEqual(fake.calls, [])
    }

    func testRestartStopsThenStartsARunningDaemon() async throws {
        let fake = FakeDaemonControl()
        fake.running = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        try await poller.restart()
        XCTAssertEqual(fake.calls, ["stop", "start"])
        XCTAssertEqual(poller.state, .running)
    }

    func testRestartOfAStoppedDaemonOnlyStarts() async throws {
        let fake = FakeDaemonControl()
        let poller = self.poller(fake)
        await poller.pollOnce()
        try await poller.restart()
        XCTAssertEqual(fake.calls, ["start"])
        XCTAssertEqual(poller.state, .running)
    }

    func testRestartOfADaemonThatWillNotExitDoesNotStartAndThrows() async {
        let fake = FakeDaemonControl()
        fake.running = true
        fake.ignoresStop = true
        let poller = self.poller(fake)
        await poller.pollOnce()
        do {
            try await poller.restart()
            XCTFail("a daemon that never exits must not be restarted around")
        } catch StatusPoller.RestartFailure.stillRunning {
        } catch {
            XCTFail("unexpected \(error)")
        }
        XCTAssertEqual(fake.calls, ["stop"])
        XCTAssertEqual(poller.state, .running)
        XCTAssertEqual(poller.failure, .stillRunning)
    }
}
