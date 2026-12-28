import XCTest

@testable import Aria

@MainActor
final class SessionFlowTests: XCTestCase {
    private struct Unreachable: Error {}

    /// Each call waits at `gate` when there is one, then throws `refusal` if there is one.
    @MainActor
    private final class FakeDaemon {
        enum Call: Equatable {
            case pause(String)
            case goOn(String)
            case answer(SessionQuestion.ID, SessionAnswer)
            case deleteYourWords(String)
        }

        var status = SystemTranscriptionSnapshot(
            isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: nil)
        var refusal: (any Error)?
        var gate: Gate?
        private(set) var calls: [Call] = []
        private(set) var readCount = 0
        /// Runs once, while the next read is on its way.
        var overtaking: (() -> Void)?

        func read() -> SystemTranscriptionSnapshot {
            readCount += 1
            let answer = status
            let overtake = overtaking
            overtaking = nil
            overtake?()
            return answer
        }

        func receive(_ call: Call) async throws {
            calls.append(call)
            await gate?.wait()
            if let refusal { throw refusal }
        }

        func client() -> SystemTranscriptionStatus {
            SystemTranscriptionStatus.stub(
                readStatus: { await self.read() },
                startSession: { _ in .init(isUnlabeled: false, sessionID: "call") },
                sessionRequests: .stub(
                    pause: { try await self.receive(.pause($0)) },
                    goOn: { try await self.receive(.goOn($0)) },
                    answer: { try await self.receive(.answer($0, $1)) },
                    deleteYourWords: { try await self.receive(.deleteYourWords($0)) }),
                reconcileInterval: .seconds(60))
        }

        func run(_ flow: SessionFlow?) {
            status = .init(isRunning: true, transcriptFile: nil, isUnlabeled: false, ending: nil, flow: flow)
        }
    }

    private static func question(_ number: UInt32) -> SessionQuestion {
        .init(id: .init(sessionID: "call", number: number), kind: .anotherCall, callName: "FaceTime")
    }

    private func flow(isPaused: Bool = false, question: SessionQuestion? = nil) -> SessionFlow {
        SessionFlow(sessionID: "call", appName: "Zoom", isPaused: isPaused, question: question)
    }

    private func event(_ stage: Aria_Daemon_V1_SystemTranscriptionStage) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        .with {
            $0.stage = stage
            $0.sessionID = "call"
        }
    }

    private func flowChanged(
        _ configure: (inout Aria_Daemon_V1_SessionFlow) -> Void = { _ in }
    ) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        .with {
            $0.stage = .flowChanged
            $0.sessionID = "call"
            $0.flow.sessionID = "call"
            $0.flow.appName = "Zoom"
            configure(&$0.flow)
        }
    }

    private func asking(_ number: UInt32) -> Aria_Daemon_V1_SystemTranscriptionEvent {
        flowChanged {
            $0.question.id = number
            $0.question.kind = .anotherCall
            $0.question.callName = "FaceTime"
            $0.question.canContinue = true
        }
    }

    func testEveryStartFollowsCallsAndKeepsTheSoundUntilTheTextIsFinal() {
        XCTAssertFalse(Aria_Daemon_V1_StartSystemTranscriptionRequest(callAlert: nil).hasCallAlert)
        let answering = Aria_Daemon_V1_StartSystemTranscriptionRequest(callAlert: 7)
        XCTAssertTrue(answering.followsCalls)
        XCTAssertTrue(answering.showsRecording, "without it, the service saves no sound to improve from")
        XCTAssertFalse(answering.hasExplainedVersion, "Aria showed no explanation")
        XCTAssertEqual(answering.callAlert, 7)
    }

    func testStartsReplyLetsTheSessionBePausedBeforeItsFlowArrives() async {
        let daemon = FakeDaemon()
        let status = daemon.client()

        await status.start()
        XCTAssertEqual(status.flow, SessionFlow(sessionID: "call"))
        XCTAssertTrue(status.canPause)

        status.handle(event(.started))
        status.handle(flowChanged())
        XCTAssertEqual(status.flow?.appName, "Zoom")
    }

    func testAStatusTellsWhatTheSessionDoesWithout() async throws {
        let wire = Aria_Daemon_V1_GetSystemTranscriptionStatusResponse.with {
            $0.running = true
            $0.textOnlyReason = .storageUnavailable
            $0.audioSaving = .late
            $0.lowDiskSpace = true
            $0.unsupportedLanguage = "nl"
            $0.flow.sessionID = "call"
            $0.flow.appsUnreadable = true
        }
        let snapshot = SystemTranscriptionSnapshot(wire)
        XCTAssertEqual(
            snapshot.compromises,
            .init(
                textOnlyReason: .storageUnavailable, audioSaving: .late, isLowOnSpace: true, unsupportedLanguage: "nl"))
        XCTAssertEqual(snapshot.flow?.areAppsUnreadable, true)
        XCTAssertEqual(CallCaveat.all(flow: snapshot.flow, compromises: snapshot.compromises).count, 2)

        let status = SystemTranscriptionStatus.stub(readStatus: { snapshot })
        await status.catchUp()
        XCTAssertEqual(status.compromises, snapshot.compromises)
        status.handle(event(.stopped))
        XCTAssertEqual(status.compromises, SessionCompromises(), "the next session starts afresh")
    }

    func testStartsReplySaysAtOnceThatNoAudioIsKept() async {
        let started = SystemTranscriptionStarted(
            .with {
                $0.sessionID = "call"
                $0.textOnlyReason = .storageUnavailable
            })
        for streamComesFirst in [false, true] {
            let reply = Gate()
            let status = SystemTranscriptionStatus.stub(
                readStatus: { throw Unreachable() },
                startSession: { _ in
                    await reply.wait()
                    return started
                })
            let start = Task { await status.start() }
            await reply.reached()
            if streamComesFirst { status.handle(event(.started)) }
            reply.open()
            await start.value
            XCTAssertEqual(status.compromises.textOnlyReason, .storageUnavailable)
        }
    }

    func testAReadTellsTheFlowOfASessionJoinedLate() async {
        let daemon = FakeDaemon()
        daemon.run(flow(isPaused: true))
        let status = daemon.client()

        status.handle(event(.linesRevised))

        await settled { status.flow != nil }
        XCTAssertEqual(status.activity, .paused, "the lines alone would show it as recording")
    }

    func testALineDuringAReadKeepsTheFlowItBrings() async {
        let daemon = FakeDaemon()
        daemon.run(flow(isPaused: true))
        let reading = Gate()
        let status = SystemTranscriptionStatus.stub(readStatus: {
            await reading.wait()
            return await daemon.read()
        })
        status.handle(event(.started))
        let read = Task { await status.catchUp() }
        await reading.reached()

        status.handle(event(.segmentTranscribed))
        reading.open()
        await read.value

        XCTAssertEqual(status.flow?.isPaused, true)
    }

    func testAnEndedSessionLeavesNoFlow() {
        let status = FakeDaemon().client()
        status.handle(event(.started))
        status.handle(asking(1))
        status.handle(event(.stopped))
        XCTAssertNil(status.flow)
        XCTAssertNil(status.activity)
    }

    func testAnOlderDaemonsSessionHasNoFlow() async {
        let wire = Aria_Daemon_V1_GetSystemTranscriptionStatusResponse.with { $0.running = true }
        let snapshot = SystemTranscriptionSnapshot(wire)
        XCTAssertNil(snapshot.flow)
        let status = SystemTranscriptionStatus.stub(readStatus: { snapshot })

        await status.catchUp()

        XCTAssertEqual(status.activity, .hearing)
        XCTAssertEqual(status.title, "Transcribing your Mac’s audio")
        XCTAssertFalse(status.canPause)
        await status.togglePause()
        XCTAssertNil(status.requestFailure)
    }

    func testAnEmptyPageWaitsForTheCallUntilSomethingIsHeard() {
        let status = FakeDaemon().client()
        status.handle(event(.started))
        status.handle(flowChanged { $0.microphone = .waiting })
        XCTAssertEqual(status.emptyLabel, "Waiting for the call…")
        status.hear(level: 0)
        XCTAssertEqual(status.emptyLabel, "Waiting for the call…")
        status.handle(
            flowChanged {
                $0.microphone = .waiting
                $0.paused = true
            })
        XCTAssertEqual(status.emptyLabel, "Paused")
        status.handle(flowChanged { $0.microphone = .on })
        XCTAssertEqual(status.emptyLabel, "Listening…")

        status.handle(flowChanged { $0.microphone = .waiting })
        var changes = 0
        let change = status.objectWillChange.sink { changes += 1 }
        for _ in 0..<3 { status.hear(level: 0.5) }
        XCTAssertEqual(changes, 1, "the page redraws once, not with every level")
        status.hear(level: 0)
        XCTAssertEqual(status.emptyLabel, "Listening…", "a pause in the talk doesn't start the wait again")
        change.cancel()

        status.handle(event(.stopped))
        for var next in [event(.started), flowChanged { $0.microphone = .waiting }] {
            next.sessionID = "next"
            if next.hasFlow { next.flow.sessionID = "next" }
            status.handle(next)
        }
        XCTAssertEqual(status.emptyLabel, "Waiting for the call…")
    }

    func testAHeldSessionNeverShowsALevel() {
        let status = FakeDaemon().client()
        status.handle(event(.started))
        status.handle(flowChanged())
        status.hear(level: 0.8)
        XCTAssertEqual(status.level.value, 0.8)

        status.handle(flowChanged { $0.paused = true })
        XCTAssertEqual(status.level.value, 0)
        status.hear(level: 0.8)
        XCTAssertEqual(status.level.value, 0)
        XCTAssertTrue(status.isRunning)

        status.handle(asking(1))
        status.hear(level: 0.8)
        XCTAssertEqual(status.level.value, 0)
        XCTAssertEqual(status.activity, .asking(isHearing: false))
    }

    func testOnlyAQuestionAboutTheCallsEndLetsRecordingGoOn() {
        let status = FakeDaemon().client()
        status.handle(event(.started))
        status.handle(
            flowChanged {
                $0.question.id = 1
                $0.question.kind = .callOver
            })
        status.hear(level: 0.8)
        XCTAssertEqual(status.activity, .asking(isHearing: true))
        XCTAssertEqual(status.level.value, 0.8)
    }

    func testTheClockStandsStillWhileTheSessionIsHeld() throws {
        let status = FakeDaemon().client()
        let start = Date(timeIntervalSince1970: 1_000)
        status.handle(event(.started), now: start)
        status.handle(flowChanged { $0.paused = true }, now: start.addingTimeInterval(60))
        XCTAssertEqual(status.heldAt, start.addingTimeInterval(60))
        // A question on top doesn't change when the audio stopped.
        status.handle(
            flowChanged {
                $0.paused = true
                $0.question.id = 1
            }, now: start.addingTimeInterval(90))
        XCTAssertEqual(status.heldAt, start.addingTimeInterval(60))

        status.handle(flowChanged(), now: start.addingTimeInterval(360))

        XCTAssertNil(status.heldAt)
        XCTAssertEqual(status.startedAt, start.addingTimeInterval(300), "five minutes were paused")
    }

    func testASecondClickOnAnAnswerSendsNothing() async {
        let daemon = FakeDaemon()
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(asking(1))
        let question = Self.question(1).id
        let gate = Gate()
        daemon.gate = gate

        let answering = Task { await status.answer(question, .goOn) }
        await gate.reached()
        XCTAssertEqual(status.requests, [.answer(question)])
        await status.answer(question, .end)
        status.handle(flowChanged())
        gate.open()
        await answering.value

        XCTAssertEqual(daemon.calls, [.answer(question, .goOn)])
        XCTAssertTrue(status.canPause)
    }

    func testAQuestionThatReplacesTheOneBeingAnsweredCanBeAnsweredAtOnce() async {
        for refusal in [nil, DaemonFailure.refused(.sessionChanged), .timeout] {
            let daemon = FakeDaemon()
            daemon.run(flow(question: Self.question(2)))
            let status = daemon.client()
            status.handle(event(.started))
            status.handle(asking(1))
            let gate = Gate()
            daemon.gate = gate
            daemon.refusal = refusal

            let answering = Task { await status.answer(Self.question(1).id, .goOn) }
            await gate.reached()
            status.handle(asking(2))
            XCTAssertFalse(status.requests.contains(.answer(Self.question(2).id)))
            gate.open()
            await answering.value

            XCTAssertEqual(status.flow?.question, Self.question(2))
            XCTAssertNil(status.requestFailure, "the first question is gone, however its answer went")
        }
    }

    func testANewTranscriptionThatRunsSaysNothing() async {
        let next = SessionFlow(sessionID: "next", appName: "FaceTime")
        for refusal in [nil, DaemonFailure.timeout] {
            let daemon = FakeDaemon()
            let status = daemon.client()
            status.handle(event(.started))
            status.handle(asking(1))
            daemon.refusal = refusal
            daemon.run(next)

            await status.answer(Self.question(1).id, .startNew)

            XCTAssertEqual(status.flow, next)
            XCTAssertNil(status.requestFailure)
        }
    }

    func testWhatYouSaidCanBeDeletedWhateverTheMicrophoneDoes() async {
        let daemon = FakeDaemon()
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(flowChanged { $0.microphone = .on })
        XCTAssertFalse(status.canDeleteYourWords, "you said nothing yet")
        for microphone in [Aria_Daemon_V1_SessionMicrophone.on, .off] {
            status.handle(
                flowChanged {
                    $0.microphone = microphone
                    $0.microphoneRecorded = true
                })
            daemon.run(SessionFlow(sessionID: "call", microphone: .init(microphone)))
            let isDeleted = await status.deleteYourWords(in: "call")
            XCTAssertTrue(isDeleted)
            XCTAssertFalse(status.canDeleteYourWords)
            XCTAssertNil(status.requestFailure)
        }
        XCTAssertEqual(daemon.calls, [.deleteYourWords("call"), .deleteYourWords("call")])
    }

    func testWhatYouSaidCanStillBeDeletedAsTheSessionEnds() async {
        let daemon = FakeDaemon()
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(flowChanged { $0.ended = true })
        daemon.run(SessionFlow(sessionID: "call", hasEnded: true))
        daemon.refusal = DaemonFailure.timeout
        let isGone = await status.deleteYourWords(in: "call")
        XCTAssertFalse(isGone)
        let failure = "Aria couldn’t delete what you said. Try again."
        XCTAssertEqual(status.requestFailure, failure)
        status.handle(event(.stopped))
        XCTAssertEqual(status.requestFailure, failure, "the words are still there")

        daemon.refusal = nil
        let isDeleted = await status.deleteYourWords(in: "call")
        XCTAssertTrue(isDeleted)
        XCTAssertEqual(daemon.calls, [.deleteYourWords("call"), .deleteYourWords("call")])
        XCTAssertNil(status.requestFailure)
    }

    func testTheCallPageSaysWhatTheMicrophoneDoesOnlyWhileItRecords() {
        var flow = SessionFlow(sessionID: "call", appName: "Zoom", callName: "Zoom", microphone: .on)
        XCTAssertEqual(CallMicrophone(flow)?.words, "on, even if you mute yourself")
        flow.callName = nil
        XCTAssertEqual(CallMicrophone(flow)?.words, "on", "nothing to mute in")
        flow.isPaused = true
        XCTAssertNil(CallMicrophone(flow))
        XCTAssertNil(CallMicrophone(SessionFlow(sessionID: "call")), "it can't record the microphone")
    }

    func testAPauseWhoseStageIsLostStillShows() async {
        let daemon = FakeDaemon()
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(flowChanged())
        daemon.run(flow(isPaused: true))

        await status.togglePause()
        XCTAssertEqual(status.activity, .paused)

        daemon.run(flow())
        await status.togglePause()
        XCTAssertEqual(status.activity, .hearing)
        XCTAssertEqual(daemon.calls, [.pause("call"), .goOn("call")])
    }

    func testACallThatFailsReadsAgainOnlyWhenAStageOvertookTheRead() async {
        let daemon = FakeDaemon()
        daemon.run(flow())
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(flowChanged())
        daemon.refusal = DaemonFailure.timeout

        await status.togglePause()
        XCTAssertEqual(daemon.readCount, 1, "each read of a daemon that hangs would hold the button off")

        daemon.overtaking = {
            status.handle(self.asking(1))
            daemon.run(self.flow(isPaused: true))
        }
        await status.togglePause()
        XCTAssertEqual(daemon.readCount, 3)
        XCTAssertEqual(status.activity, .paused)
        XCTAssertNil(status.requestFailure)
    }

    func testAPauseThatFailsSaysSoUntilTheNextTry() async {
        let daemon = FakeDaemon()
        daemon.run(flow())
        let status = daemon.client()
        status.handle(event(.started))
        status.handle(flowChanged())
        daemon.refusal = Unreachable()

        await status.togglePause()
        XCTAssertEqual(status.requestFailure, "Aria couldn’t pause. Try again.")
        XCTAssertTrue(status.canPause)

        // The daemon paused it, but its answer was lost.
        daemon.run(flow(isPaused: true))
        await status.togglePause()
        XCTAssertNil(status.requestFailure)
        XCTAssertEqual(status.activity, .paused)
    }
}
