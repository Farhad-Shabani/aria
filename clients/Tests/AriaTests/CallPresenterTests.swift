import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class CallPresenterTests: XCTestCase {
    private let zoom = CallAlert(id: 7, appName: "Zoom")
    private let faceTime = CallAlert(id: 8, appName: "FaceTime")

    @MainActor
    private final class Clock {
        private(set) var waits: [Duration] = []
        var isScreenInSight = true
        private var isFinished = false
        private var continuations: [CheckedContinuation<Void, Never>] = []

        func sleep(_ duration: Duration) async {
            guard !isFinished else { return }
            waits.append(duration)
            await withCheckedContinuation { continuations.append($0) }
        }

        func finish() {
            isFinished = true
            isScreenInSight = true
            pass()
        }

        func pass() {
            let waiting = continuations
            continuations = []
            for continuation in waiting { continuation.resume() }
        }

        func pass(seconds: Int) async {
            for _ in 0..<seconds {
                await settled { !continuations.isEmpty }
                pass()
            }
        }
    }

    @MainActor
    private final class Voice {
        var said: [String] = []
    }

    @MainActor
    private final class SavePanel {
        var place: URL?
        var gate: Gate?
        private(set) var names: [String] = []

        func choose(for transcript: UnsavedTranscript) async -> URL? {
            names.append(transcript.name)
            await gate?.wait()
            return place
        }
    }

    private struct World {
        let status: SystemTranscriptionStatus
        let endedSessions: EndedSessions
        let presenter: CallPresenter
        let daemon: EndedSessionTests.Daemon
        let clock: Clock
        let voice: Voice
        let unsaved: UnsavedTranscripts
        let unsavedFolder: UnsavedTranscriptsTests.Fake
        let savePanel: SavePanel
    }

    private func world(
        reading flow: SessionFlow? = nil, compromises: SessionCompromises = .init(),
        finalPass: (() async -> SessionTranscript.FinalPass)? = nil,
        answer: @escaping @Sendable (SessionQuestion.ID, SessionAnswer) async throws -> Void = { _, _ in }
    ) -> World {
        let status = SystemTranscriptionStatus.stub(
            readStatus: {
                .init(
                    isRunning: flow != nil, transcriptFile: nil, isUnlabeled: false, ending: nil, flow: flow,
                    compromises: compromises)
            },
            startSession: { _ in .init(isUnlabeled: false, sessionID: "call") },
            stopSession: { if flow != nil { throw DaemonFailure.other } },
            sessionRequests: .stub(answer: answer, deleteYourWords: { _ in }))
        let daemon = EndedSessionTests.Daemon()
        let endedSessions = EndedSessions(effects: daemon.effects)
        endedSessions.afterCall = { .note }
        let clock = Clock()
        addTeardownBlock { @MainActor in clock.finish() }
        let voice = Voice()
        let unsavedFolder = UnsavedTranscriptsTests.Fake([])
        var effects = unsavedFolder.effects
        if let finalPass { effects.finalPass = { _ in await finalPass() } }
        let unsaved = UnsavedTranscripts(effects: effects)
        let savePanel = SavePanel()
        let presenter = CallPresenter(
            status: status, endedSessions: endedSessions, unsaved: unsaved,
            page: .stub(reader: .stub { try daemon.read($0) }),
            effects: .init(
                announce: { voice.said.append($0) }, sleep: { await clock.sleep($0) }, openSystemSettings: {},
                isScreenInSight: { clock.isScreenInSight }, choosePlace: { await savePanel.choose(for: $0) }))
        endedSessions.assistant = { daemon.assistant }
        daemon.tell = { [weak endedSessions] in endedSessions?.transcriptChanged(of: nil) }
        return World(
            status: status, endedSessions: endedSessions, presenter: presenter, daemon: daemon, clock: clock,
            voice: voice, unsaved: unsaved, unsavedFolder: unsavedFolder, savePanel: savePanel)
    }

    private func event(
        _ stage: Aria_Daemon_V1_SystemTranscriptionStage, path: String = "", notePending: Bool = true,
        transcriptEmpty: Bool = false, of session: String = "call"
    )
        -> Aria_Daemon_V1_SystemTranscriptionEvent
    {
        .with {
            $0.stage = stage
            $0.sessionID = session
            $0.transcriptPath = path
            if !path.isEmpty { $0.entryID = 42 }
            $0.notePending = notePending && stage == .stopped && !path.isEmpty
            $0.transcriptEmpty = transcriptEmpty
        }
    }

    private func flow(_ change: (inout Aria_Daemon_V1_SessionFlow) -> Void = { _ in })
        -> Aria_Daemon_V1_SystemTranscriptionEvent
    {
        var event = event(.flowChanged)
        event.flow.sessionID = "call"
        event.flow.appName = "Zoom"
        event.flow.callName = "Zoom"
        change(&event.flow)
        event.sessionID = event.flow.sessionID
        return event
    }

    private func tell(_ world: World, _ event: Aria_Daemon_V1_SystemTranscriptionEvent) {
        world.status.handle(event)
        world.endedSessions.apply(event)
        world.presenter.update()
    }

    /// The first call's transcript must still be pending when the second call starts.
    private func tellOfACallAfterAnother(_ world: World, id: String) {
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        tell(world, event(.started, of: id))
        tell(world, flow { $0.sessionID = id })
    }

    func testAnAlertLeavesByItselfAndTheNextCallGetsItsOwn() async {
        let world = world()
        world.status.hear(zoom)
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .alert(zoom))
        await settled { !world.clock.waits.isEmpty }
        XCTAssertEqual(world.clock.waits, [.seconds(10)])

        world.clock.pass()
        await settled { world.presenter.surface == nil }
        XCTAssertNil(world.presenter.surface)
        XCTAssertEqual(world.status.callAlert, zoom, "the menu bar still has it")
        world.status.hear(CallAlert(id: zoom.id, appName: "Zoom", callName: "Google Meet"))
        for _ in 0..<10 { await Task.yield() }
        world.presenter.update()
        XCTAssertNil(world.presenter.surface, "a name found late brings nothing back")

        world.status.hear(faceTime)
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .alert(faceTime))
    }

    func testAnAlertStaysUnderThePointer() async {
        let world = world()
        world.status.hear(zoom)
        world.presenter.update()
        await settled { !world.clock.waits.isEmpty }

        world.presenter.hover(true)
        world.clock.pass()
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.presenter.surface, .alert(zoom))

        world.presenter.hover(false)
        await settled { world.clock.waits.count == 2 }
        world.clock.pass()
        await settled { world.presenter.surface == nil }
        XCTAssertNil(world.presenter.surface)
    }

    func testACallGoesFromThePillToTheNote() async {
        let world = world()
        tell(world, event(.started, path: "/tmp/call.txt"))
        XCTAssertEqual(
            CallAction.all(for: world.presenter).map(\.kind), [.showInFinder, .resize],
            "it can pause nothing before the flow says what runs")
        XCTAssertFalse(world.presenter.canCopy)
        tell(world, flow { $0.appName = "" })
        guard case .recording(let recording)? = world.presenter.surface else { return XCTFail("it records") }
        XCTAssertNil(recording.heldAt)
        XCTAssertEqual(world.presenter.title, "Zoom call", "also before it is heard alone")
        XCTAssertTrue(world.presenter.hasActions)
        var line = event(.segmentTranscribed)
        line.text = "Morning."
        tell(world, line)

        tell(world, event(.stopped, path: "/tmp/call.txt"))
        XCTAssertEqual(world.presenter.surface, .finishing, "nobody gets the text yet")
        XCTAssertEqual(world.presenter.text, "[00:00:00] Morning.", "the live lines still show")

        world.daemon.finishText()
        await settled { world.presenter.surface == .writing(writer: "Claude") }
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"), "it gets the text soon")
        await world.clock.pass(seconds: 4)
        await settled { world.clock.waits.count == 5 }
        world.clock.isScreenInSight = false
        await world.clock.pass(seconds: 1)
        await settled { world.clock.waits.count == 6 }
        world.clock.isScreenInSight = true
        await world.clock.pass(seconds: 4)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.daemon.runs, [], "there is time to press Stop, however quick the text or a lock")
        await world.clock.pass(seconds: 1)
        await settled { world.daemon.runs.count == 1 }
        for call in world.endedSessions.all { call.run.apply(world.daemon.reply(to: 1)) }
        await settled { world.presenter.surface == .ready(hasNote: true) }
        XCTAssertEqual(world.presenter.surface, .ready(hasNote: true))
    }

    func testTheFinalTextReplacesTheLiveLinesBeforeItsNoteIsWritten() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        XCTAssertTrue(world.presenter.page.showsLiveLines)

        world.daemon.finishText()
        await settled { world.presenter.page.session?.entry != nil && !world.presenter.page.showsLiveLines }
        XCTAssertEqual(world.daemon.runs, [])
        XCTAssertFalse(world.presenter.page.showsLiveLines, "its tabs work")
    }

    func testAFileEditedOutsideAriaShowsAndCopiesItsOwnText() async {
        let world = world()
        world.daemon.isFileChanged = true
        world.daemon.finishText()
        tell(world, event(.started))
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.page.reader.transcript != nil }

        XCTAssertNotNil(world.presenter.page.reader.transcript)
        XCTAssertEqual(world.presenter.text, "Morning.")
        XCTAssertTrue(world.presenter.canCopy)
    }

    func testANoteGoesOnlyToTheAssistantThePillNamedForLongEnough() async {
        let world = world()
        world.daemon.finishText()
        world.daemon.assistant = nil
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        await settled { world.presenter.surface == .writing(writer: "Your assistant") }
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Your assistant"))
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.clock.waits, [], "nobody is named yet")

        world.daemon.assistant = .codex
        world.presenter.update()
        await world.clock.pass(seconds: 4)
        world.daemon.assistant = .claudeCode
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"))
        await world.clock.pass(seconds: 4)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.daemon.runs, [], "the time to press Stop starts over")

        await world.clock.pass(seconds: 1)
        await settled { world.daemon.runs.count == 1 }
        XCTAssertEqual(
            world.daemon.runs, [.init(entry: 42, source: .callNote(sessionID: "call", assistant: .claudeCode))])
        world.daemon.assistant = .codex
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"), "it has the text")
    }

    func testVoiceOverHearsEachChangeOnce() {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, flow { $0.paused = true })
        tell(world, flow { $0.macAudioFailing = true })
        tell(world, flow { $0.microphone = .failing })
        tell(world, flow { $0.ended = true })
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        XCTAssertEqual(
            world.voice.said,
            [
                "Aria is transcribing.", "Transcription is paused.", "Aria can’t hear your Mac.",
                "Aria can’t hear you.", "Aria is finishing the transcript.",
            ])
    }

    func testStoppingTheNoteWhileTheTextIsFinishedSendsNothing() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))

        world.presenter.cancelNote()
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .finishing)
        world.daemon.finishText()
        await settled { world.presenter.surface == .ready(hasNote: false) }

        XCTAssertEqual(world.presenter.surface, .ready(hasNote: false))
        XCTAssertEqual(world.daemon.runs, [])
    }

    func testStoppingTheNoteWhileThePillNamesTheAssistantSendsNothingLater() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        await settled { world.presenter.surface == .writing(writer: "Claude") }

        world.presenter.cancelNote()
        world.presenter.update()
        XCTAssertEqual(world.presenter.surface, .ready(hasNote: false))
        world.endedSessions.all[0].run(.init(name: "Follow-Up", source: .stored(id: "p1")))
        world.presenter.update()
        await world.clock.pass(seconds: 6)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.daemon.runs, [.init(entry: 42, source: .stored(id: "p1"))])
    }

    func testTwoCallsInARowEachGetTheirNoteInSight() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        world.daemon.finishText()
        tell(world, event(.started, of: "next"))
        tell(
            world,
            flow {
                $0.sessionID = "next"
                $0.callName = "FaceTime"
            })
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.daemon.runs, [], "the pill shows the call that runs, so nobody could stop this")

        tell(world, event(.stopped, path: "/tmp/next.txt", of: "next"))
        XCTAssertEqual(world.presenter.title, "Zoom call")
        await settled { world.clock.waits.count == 2 }
        await world.clock.pass(seconds: 5)
        await settled { world.daemon.runs.count == 1 }
        world.endedSessions.all[0].run.apply(world.daemon.reply(to: 1))
        await settled { world.presenter.surface == .ready(hasNote: true) }
        world.presenter.dismiss()

        XCTAssertEqual(world.presenter.title, "FaceTime call")
        await settled { world.presenter.surface == .writing(writer: "Claude") }
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"))
        world.presenter.cancelNote()
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(world.daemon.runs.count, 1)
    }

    func testEachReadyTranscriptLeavesInItsOwnTimeBeforeTheNextNote() async {
        let world = world()
        world.daemon.finishText()
        for id in ["first", "second", "last"] {
            world.endedSessions.apply(event(.stopped, path: "/tmp/\(id).txt", notePending: id == "last", of: id))
        }
        await eventually { world.endedSessions.all.map(\.stage) == [.ready, .ready, .naming] }
        world.presenter.update()
        await eventually { !world.clock.waits.isEmpty }
        XCTAssertEqual(world.presenter.session?.id, "first")
        XCTAssertEqual(world.clock.waits, [.seconds(20)])

        world.clock.pass()
        await eventually { world.clock.waits.count == 2 }
        XCTAssertEqual(world.presenter.session?.id, "second")
        XCTAssertEqual(world.clock.waits, [.seconds(20), .seconds(20)])

        world.clock.pass()
        await eventually { world.clock.waits.last == .seconds(1) }
        XCTAssertEqual(world.presenter.session?.id, "last")
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"))
        world.presenter.cancelNote()
        world.presenter.update()
        await eventually { world.clock.waits.count == 4 }
        world.clock.pass()
    }

    func testAFailureShowsWhileItRecordsAndLeavesOnlyThePill() async {
        let asking = SessionFlow(
            sessionID: "call", appName: "Zoom", callName: "Zoom",
            question: .init(id: .init(sessionID: "call", number: 3), kind: .callOver), microphone: .on)
        let world = world(reading: asking, answer: { _, _ in throw DaemonFailure.other })
        tell(world, event(.started))
        tell(world, flow { $0.microphone = .on })
        let question = Aria_Daemon_V1_SessionQuestion.with {
            $0.id = 3
            $0.kind = .callOver
            $0.canContinue = true
        }
        tell(
            world,
            flow {
                $0.question = question
                $0.microphone = .on
            })
        await world.status.answer(.init(sessionID: "call", number: 3), .goOn)
        world.presenter.update()
        guard case .problem(let problem)? = world.presenter.surface else { return XCTFail("it says so") }
        XCTAssertEqual(problem.label, "couldn’t do that")

        await settled { world.clock.waits.contains(.seconds(8)) }
        world.clock.pass()
        await settled { if case .question? = world.presenter.surface { true } else { false } }
        guard case .question? = world.presenter.surface else { return XCTFail("the question is back") }
        XCTAssertNotNil(world.status.requestFailure, "the search bar still says it")

        await world.status.stop()
        await settled { if case .problem? = world.presenter.surface { true } else { false } }
        guard case .problem(let next)? = world.presenter.surface else { return XCTFail("the next one shows") }
        XCTAssertEqual(next.label, "couldn’t stop")
    }

    func testAnOpenPageNeverGoesToAnEarlierCall() async {
        let world = world()
        tellOfACallAfterAnother(world, id: "next")
        world.presenter.expand()

        tell(world, event(.stopped, transcriptEmpty: true, of: "next"))
        XCTAssertFalse(world.presenter.isExpanded, "this transcript is empty")
        XCTAssertEqual(world.presenter.surface, .transcriptEmpty)
        await settled { !world.clock.waits.isEmpty }
        XCTAssertEqual(world.clock.waits, [.seconds(2)])
        world.presenter.hover(true)
        world.clock.pass()
        await settled { world.presenter.surface != .transcriptEmpty }
        XCTAssertEqual(
            world.presenter.surface, .finishing, "the pointer keeps no empty transcript, and the earlier call goes on")
    }

    func testAnOldFailureIsNoNewsWhenAriaOpens() async {
        let status = SystemTranscriptionStatus.stub(
            readStatus: {
                .init(isRunning: false, transcriptFile: nil, isUnlabeled: false, ending: .failed(.unspecified))
            })
        let presenter = CallPresenter(
            status: status, endedSessions: EndedSessions(effects: EndedSessionTests.Daemon().effects),
            unsaved: UnsavedTranscripts(effects: UnsavedTranscriptsTests.Fake([]).effects), page: .stub(),
            effects: .init(announce: { _ in }))
        await status.catchUp()
        presenter.update()
        XCTAssertNotNil(status.failure)
        XCTAssertNil(presenter.surface)
    }

    func testItStaysOpenFromTheCallToItsNoteAndIsGoneOnceClosed() async {
        let world = world()
        tell(world, event(.started))
        world.presenter.expand()
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertNil(world.presenter.page.session)

        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertEqual(world.presenter.page.session?.id, "call")
        world.daemon.finishText()
        await settled { if case .ready? = world.presenter.surface { true } else { false } }

        world.presenter.collapse()
        XCTAssertFalse(world.presenter.isExpanded)
        XCTAssertNil(world.presenter.surface)
    }

    func testAPausedCallHasADotUntilItStops() {
        for (heldAt, isStopping, hasDot) in [(nil, false, false), (Date.now, false, true), (.now, true, false)] {
            let surface = CallSurface.recording(
                .init(since: nil, heldAt: heldAt, warning: nil, isStopping: isStopping))
            XCTAssertEqual(surface.hasDot, hasDot)
        }
    }

    func testWordsEndWhereThePagesTextOrTheSearchBarsWordsDo() throws {
        let presenter = world().presenter
        func width(_ surface: CallSurface, _ form: CallForm) -> CGFloat {
            NSHostingView(rootView: CallStatusView(presenter: presenter, surface: surface, form: form)).fittingSize
                .width
        }
        for (size, inset) in [(CallPageSize.corner, TranscriptStyle.panel.inset), (.large, PaletteBarMetrics.leading)] {
            XCTAssertEqual(
                width(.finishing, .open(size)) - width(.finishing, .pill),
                inset - CallMetrics.wordInset(in: .pill))
        }
    }

    func testTheSearchBarOpensThePageLargeAlsoOverAQuestion() {
        let world = world()
        world.presenter.showLarge(world.status.session)
        XCTAssertFalse(world.presenter.isExpanded, "nothing runs")
        tell(world, event(.started))
        tell(
            world,
            flow {
                $0.question.id = 3
                $0.question.kind = .callOver
            })
        world.presenter.expand()
        XCTAssertFalse(world.presenter.isExpanded, "a click on the pill leaves room for the answer")

        world.presenter.showLarge(world.status.session)
        XCTAssertEqual(world.presenter.pageSize, .large)
        world.presenter.uncoverWindows()
        XCTAssertEqual(world.presenter.pageSize, .corner)
    }

    func testACallThatEndsAsItsPageOpensIsTheOneThatShows() {
        let world = world()
        tellOfACallAfterAnother(world, id: "next")
        let selected = world.status.session
        world.presenter.showLarge(selected)
        XCTAssertNil(world.presenter.page.session, "it runs")
        world.presenter.collapse()
        tell(world, event(.stopped, path: "/tmp/next.txt", of: "next"))

        world.presenter.showLarge(selected)
        XCTAssertEqual(world.presenter.page.session?.id, "next", "the earlier call still waits for its text")
        world.presenter.collapse()

        tell(world, event(.started, of: "third"))
        world.presenter.showLarge(selected)
        XCTAssertFalse(world.presenter.isExpanded, "another call runs by now")
    }

    func testACallSelectedBeforeItsIDArrivesNeverOpensTheNextCall() {
        let world = world()
        world.status.hear(level: 0.4)
        let selected = world.status.session
        tell(world, flow())
        world.presenter.showLarge(selected)
        XCTAssertEqual(world.presenter.pageSize, .large)
        world.presenter.collapse()

        tell(world, event(.stopped, path: "/tmp/call.txt"))
        tell(world, event(.started, of: "next"))
        world.presenter.showLarge(selected)
        XCTAssertFalse(world.presenter.isExpanded)
        tell(world, event(.stopped, path: "/tmp/next.txt", of: "next"))
        world.presenter.showLarge(selected)
        XCTAssertFalse(world.presenter.isExpanded, "the next call's words aren't the selected call's")
    }

    func testALevelAfterReconnectingDoesNotBelongToThePreviousCall() {
        let world = world()
        tell(world, event(.started))
        let previous = world.status.session
        tell(world, event(.stopped))
        world.status.handle(nil)
        world.endedSessions.apply(nil)
        world.status.hear(level: 0.4)
        let selected = world.status.session
        world.presenter.showLarge(previous)
        XCTAssertFalse(world.presenter.isExpanded)

        tell(world, flow { $0.sessionID = "next" })
        XCTAssertEqual(world.status.session, selected)
        world.presenter.showLarge(selected)
        XCTAssertEqual(world.presenter.pageSize, .large)
    }

    func testACallWithoutAnIDCanEndDuringTheHandoff() {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started, of: ""))
        let selected = world.status.session
        tell(world, event(.stopped, path: "/tmp/earlier.txt", notePending: false, of: ""))
        world.presenter.showLarge(selected)
        XCTAssertEqual(world.presenter.page.session?.id, "earlier")

        tell(world, event(.started, of: ""))
        XCTAssertTrue(world.presenter.page.showsLiveLines)
        XCTAssertNotEqual(selected, world.status.session)
        world.presenter.collapse()
        world.presenter.showLarge(selected)
        XCTAssertFalse(world.presenter.isExpanded)
    }

    func testAStartDuringTheHandoffReplacesACallEvenWithoutAnEndEvent() {
        for id in ["", "next"] {
            let world = world()
            world.status.hear(level: 0.4)
            let selected = world.status.session
            tell(world, event(.started, of: id))
            world.presenter.showLarge(selected)
            XCTAssertFalse(world.presenter.isExpanded)
            world.presenter.showLarge(world.status.session)
            XCTAssertEqual(world.presenter.pageSize, .large)
        }
    }

    func testACallThatAriaJoinedMidwayOpensItsOwnTranscript() {
        let world = world()
        tell(world, event(.started))
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        world.status.handle(nil)
        world.endedSessions.apply(nil)
        tell(world, event(.linesRevised, of: "next"))
        let selected = world.status.session
        tell(world, event(.stopped, path: "/tmp/next.txt", of: "next"))

        world.presenter.showLarge(selected)
        XCTAssertEqual(world.presenter.page.session?.id, "next")
    }

    func testWhatAPageSaidOrAskedStaysOffTheNextOne() async {
        let world = world()
        tellOfACallAfterAnother(world, id: "next")
        world.presenter.expand()
        world.presenter.ask(.deleteYourWords)
        XCTAssertEqual(world.presenter.pageQuestion, .deleteYourWords)
        world.presenter.stop()
        await settled { !world.status.isRunning }
        XCTAssertTrue(world.endedSessions.isAwaitingEnd)
        world.presenter.note(.failed)

        world.presenter.collapse()
        world.presenter.expand()
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertNil(world.presenter.page.session, "the page is still the call that stopped")
        XCTAssertNil(world.presenter.pageQuestion, "it can be about another call")
        XCTAssertNil(world.presenter.copyNotice)
    }

    func testAQuestionStaysUntilThePersonAnswers() async {
        for kind in [Aria_Daemon_V1_SessionQuestionKind.anotherCall, .slept, .callOver] {
            let world = world()
            tell(world, event(.started))
            tell(
                world,
                flow {
                    $0.question.id = 3
                    $0.question.kind = kind
                    $0.question.callName = "FaceTime"
                    $0.question.canContinue = true
                })
            try? await Task.sleep(for: .milliseconds(20))
            XCTAssertEqual(world.clock.waits, [], "nothing may start or end recording by itself here")
            world.presenter.dismiss()
            guard case .question? = world.presenter.surface else { return XCTFail("it still asks") }
        }
    }

    func testThePillSaysWhatCostsWordsButNotOverAPause() async {
        let flow = SessionFlow(sessionID: "call", microphone: .on)
        for (compromises, label) in [
            (SessionCompromises(), nil),
            (.init(textOnlyReason: .storageUnavailable, isLowOnSpace: true), "not recording you"),
            (.init(textOnlyReason: .notExplained), "text only"),
            (.init(audioSaving: .incomplete), "some audio not saved"),
            (.init(audioSaving: .late), "slow disk"),
            (.init(audioSaving: .late, isLowOnSpace: true), "disk almost full"),
            (.init(unsupportedLanguage: "nl"), nil),
        ] {
            let world = world(reading: flow, compromises: compromises)
            await world.status.catchUp()
            world.presenter.update()
            guard case .recording(let recording)? = world.presenter.surface else { return XCTFail("it records") }
            XCTAssertEqual(recording.warning?.label, label)
            XCTAssertEqual(world.voice.said.last, recording.warning?.message ?? "Aria is transcribing.")

            tell(
                world,
                self.flow {
                    $0.paused = true
                    $0.macAudioFailing = true
                    $0.microphone = .failing
                })
            guard case .recording(let paused)? = world.presenter.surface else { return XCTFail("it is paused") }
            XCTAssertNil(paused.warning)
            XCTAssertEqual(paused.label, "paused", "no word says yet since when")
        }
    }

    func testAnEmptyTranscriptIsAnnouncedAndCanBeDismissed() throws {
        let world = world()
        tell(world, event(.started))
        tell(world, event(.stopped))
        XCTAssertNil(world.presenter.surface, "only the final pass can confirm an empty transcript")

        tell(world, event(.started))
        say("quartz", by: "You", in: world)
        tell(world, event(.stopped, transcriptEmpty: true))
        XCTAssertEqual(world.presenter.surface, .transcriptEmpty)
        XCTAssertEqual(world.voice.said.last, "No transcript text.")
        let call = CallStatusView(presenter: world.presenter, surface: .transcriptEmpty, form: .pill)
        let expected = HStack(spacing: CallMetrics.gap) {
            PillMark(state: .noSpeech, level: LiveLevel())
            Text("no transcript text").font(CallMetrics.words).monospacedDigit().glassInk()
        }
        .padding(.trailing, CallMetrics.wordInset(in: .pill))
        .frame(height: CallMetrics.pillHeight)
        XCTAssertEqual(try drawn(call), try drawn(expected))
        world.presenter.dismiss()
        XCTAssertNil(world.presenter.surface)

        tell(world, event(.started, of: "next"))
        tell(world, event(.failed, of: "next"))
        XCTAssertNotEqual(world.presenter.surface, .transcriptEmpty, "the failure says why")
    }

    func testAFailureLooksTheSameInBothPills() throws {
        let world = world()
        tell(world, event(.started))
        tell(world, event(.failed))
        let call = CallPillView(
            presenter: world.presenter, glass: GlassLookModel(), drag: CallDrag(moved: { _ in }, ended: {})
        )
        .padding(.horizontal, -GlassStyle.shadowBeside)
        XCTAssertNotEqual(
            try drawn(statusPill(.failed("no speech"))), try drawn(statusPill(.noSpeech)), "marks are drawn")
        XCTAssertEqual(try drawn(call), try drawn(statusPill(.failed("couldn’t transcribe"))))
    }

    func testATextBeingFinishedSaysTheStatusPillsWord() throws {
        let presenter = world().presenter
        let word = PillState.transcribing.label()
        let stopping = CallSurface.Recording(
            since: nil, heldAt: nil, warning: nil, isStopping: true)
        XCTAssertEqual(stopping.label, word)
        let call = CallStatusView(presenter: presenter, surface: .finishing, form: .pill)
        XCTAssertEqual(
            NSHostingView(rootView: call).fittingSize.width + CallMetrics.markInset,
            NSHostingView(rootView: statusPill(.transcribing)).fittingSize.width)
    }

    private func statusPill(_ state: PillState) -> StatusPillView {
        StatusPillView(
            pill: Pill(
                state: state, prompt: nil, voice: nil, glows: false, capturedOn: nil, vocabulary: nil,
                isTooQuiet: false),
            level: LiveLevel(), glass: GlassLookModel())
    }

    /// `ImageRenderer` leaves out the pill's glass and all that is on it.
    private func drawn(_ view: some View) throws -> Data {
        let host = NSHostingView(rootView: view)
        host.frame.size = host.fittingSize
        host.layoutSubtreeIfNeeded()
        let bitmap = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: bitmap)
        return try XCTUnwrap(bitmap.representation(using: .png, properties: [:]))
    }

    private func say(_ words: String, by speaker: String = "", in world: World) {
        var line = event(.segmentTranscribed)
        line.text = words
        line.speakerLabel = speaker
        tell(world, line)
    }

    func testWordsDeletedAsTheCallEndsLeaveTheScreen() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow { $0.microphoneRecorded = true })
        say("quartz", by: "You", in: world)
        world.presenter.expand()
        world.presenter.ask(.deleteYourWords)
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        XCTAssertTrue(world.presenter.text.contains("quartz"))
        world.presenter.acceptPageQuestion()
        await settled { world.voice.said.contains("Aria deleted what you said.") }
        await settled { !world.presenter.page.showsLiveLines }

        XCTAssertEqual(world.presenter.surface, .finishing)
        XCTAssertFalse(world.presenter.text.contains("quartz"))
        XCTAssertEqual(world.status.transcript.lines, [], "the open page and Copy read these")
    }

    private func openUnsavedCall(in world: World, isTextFinal: Bool = true) async {
        world.unsavedFolder.listed = ["call", "other"].map { (id: String) in
            UnsavedTranscript(
                name: "\(id).txt", path: URL(filePath: "/unsaved/\(id).txt"), startedAt: .now, duration: 60,
                sessionID: id)
        }
        await world.unsaved.refresh()
        tell(world, event(.started))
        world.presenter.expand()
        var end = event(.stopped, path: "/unsaved/call.txt", notePending: false)
        end.clearEntryID()
        tell(world, end)
        guard isTextFinal else { return }
        world.daemon.finishText()
        await settled { world.presenter.page.session?.stage == .ready }
    }

    func testDiscardingACallKeptOutOfHistoryAsksFirstAndClosesItsPage() async {
        let world = world()
        await openUnsavedCall(in: world)
        XCTAssertEqual(
            CallAction.all(for: world.presenter).map(\.kind),
            [.saveTranscript, .showInFinder, .resize, .discardTranscript])

        world.presenter.ask(.discard)
        XCTAssertEqual(world.presenter.pageQuestion, .discard)
        world.unsavedFolder.discardFailure = .refused(.historyUnavailable)
        world.presenter.acceptPageQuestion()
        await settled { world.presenter.unsavedFailure != nil }
        XCTAssertNotNil(world.presenter.unsavedFailure)
        XCTAssertTrue(world.presenter.isExpanded, "the transcript is still there")

        world.unsavedFolder.discardFailure = nil
        world.daemon.isReadable = false
        world.presenter.ask(.discard)
        world.presenter.acceptPageQuestion()
        await settled { !world.presenter.isExpanded }
        XCTAssertFalse(world.presenter.isExpanded)
        XCTAssertEqual(world.unsavedFolder.listed.map(\.name), ["other.txt"])
    }

    func testAFailedSaveSaysNothingOnTheNextCallsPage() async {
        let world = world()
        await openUnsavedCall(in: world)
        world.savePanel.place = URL(filePath: "/Notes/call.txt")
        world.unsavedFolder.discardFailure = .other
        world.presenter.saveTranscript()
        await settled { world.presenter.unsavedFailure != nil }
        XCTAssertEqual(world.presenter.unsavedFailure?.hasPrefix("Aria saved a copy"), true)

        tell(world, event(.started, of: "other"))
        var end = event(.stopped, path: "/unsaved/other.txt", notePending: false, of: "other")
        end.clearEntryID()
        tell(world, end)
        XCTAssertEqual(world.presenter.unsavedTranscript?.name, "other.txt")
        XCTAssertNil(world.presenter.unsavedFailure, "nobody saved a copy of this one")
    }

    func testALateSaveCheckCannotReplaceTheDiscardQuestion() async {
        let gate = Gate()
        var didReply = false
        let world = world(
            finalPass: {
                await gate.wait()
                didReply = true
                return .waiting
            })
        await openUnsavedCall(in: world)
        world.presenter.saveTranscript()
        await gate.reached()
        world.presenter.ask(.discard)
        gate.open()
        await settled { didReply }
        XCTAssertTrue(didReply)
        XCTAssertEqual(world.presenter.pageQuestion, .discard)
        XCTAssertTrue(world.savePanel.names.isEmpty)
    }

    func testANewCallDropsTheQuestionAboutTheLastOne() async {
        let world = world()
        await openUnsavedCall(in: world)
        world.presenter.ask(.discard)
        tell(world, event(.started, of: "next"))
        XCTAssertNil(world.presenter.pageQuestion)

        world.presenter.acceptPageQuestion()
        await world.unsaved.refresh()
        XCTAssertEqual(world.unsavedFolder.discards, [])
    }

    func testACallInHistoryOffersNeitherSaveNorDiscard() async {
        let world = world()
        await openUnsavedCall(in: world)
        tell(world, event(.started, of: "next"))
        tell(world, event(.stopped, path: "/tmp/next.txt", notePending: false, of: "next"))

        XCTAssertEqual(world.presenter.page.session?.id, "next")
        world.presenter.ask(.discard)
        XCTAssertNil(world.presenter.pageQuestion)
        let kinds = CallAction.all(for: world.presenter).map(\.kind)
        XCTAssertFalse(kinds.contains(.saveTranscript) || kinds.contains(.discardTranscript))
    }

    func testSavingACallKeptOutOfHistoryClosesItsPageOnceAPlaceIsChosen() async {
        let world = world()
        await openUnsavedCall(in: world)
        let gate = Gate()
        world.savePanel.gate = gate
        world.presenter.saveTranscript()
        await gate.reached()
        XCTAssertFalse(world.presenter.canChangeUnsaved, "one save panel at a time")
        gate.open()
        world.savePanel.gate = nil
        await settled { world.presenter.canChangeUnsaved }
        XCTAssertEqual(world.savePanel.names, ["call.txt"])
        XCTAssertTrue(world.presenter.isExpanded, "the person cancelled")
        XCTAssertTrue(world.unsavedFolder.exports.isEmpty)

        let place = URL(filePath: "/Notes/call.txt")
        world.savePanel.place = place
        world.daemon.isReadable = false
        world.presenter.saveTranscript()
        await settled { !world.presenter.isExpanded }
        XCTAssertFalse(world.presenter.isExpanded)
        XCTAssertEqual(world.unsavedFolder.exports.map(\.destination), [place])
    }

    func testSavingACallThatAriaStillImprovesOffersToWait() async {
        let world = world()
        await openUnsavedCall(in: world)
        world.unsavedFolder.finalPass = .waiting
        world.savePanel.place = URL(filePath: "/Notes/call.txt")
        world.presenter.saveTranscript()
        await settled { world.presenter.pageQuestion != nil }
        XCTAssertEqual(world.presenter.pageQuestion, .saveEarly)
        XCTAssertEqual(world.savePanel.names, [])

        world.presenter.acceptPageQuestion()
        await settled { world.presenter.saveNote != nil }
        XCTAssertEqual(world.presenter.saveNote, "saves when ready")
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertTrue(world.unsavedFolder.exports.isEmpty)

        world.presenter.saveTranscript()
        await settled { world.presenter.pageQuestion != nil }
        world.presenter.saveNow()
        await settled { !world.unsavedFolder.exports.isEmpty }
        XCTAssertEqual(world.unsavedFolder.exports.map(\.name), ["call.txt"])
    }

    func testOnlyTheOpenPageAnnouncesItsFailedDeferredSave() async throws {
        for failsToImprove in [true, false] {
            let world = world()
            await openUnsavedCall(in: world)
            let transcript = try XCTUnwrap(world.presenter.unsavedTranscript)
            world.unsavedFolder.finalPass = failsToImprove ? .failed : .done
            world.unsavedFolder.exportFailure = DaemonFailure.other
            world.unsaved.saveWhenReady(transcript, to: URL(filePath: "/Notes/call.txt"))
            await world.unsaved.refresh()
            await world.unsaved.refresh()

            let failure = try XCTUnwrap(world.presenter.unsavedFailure ?? world.presenter.saveNote)
            XCTAssertEqual(world.voice.said.filter { $0 == failure }, [failure])

            world.presenter.collapse()
            world.unsaved.saveWhenReady(transcript, to: URL(filePath: "/Notes/call.txt"))
            await world.unsaved.refresh()
            XCTAssertEqual(world.voice.said.filter { $0 == failure }, [failure])
        }
    }

    func testSavingOffersToWaitWhenAriaCannotTellThatTheTextIsReady() async {
        let world = world()
        await openUnsavedCall(in: world, isTextFinal: false)
        world.unsavedFolder.finalPass = nil
        world.presenter.saveTranscript()
        await settled { world.presenter.pageQuestion != nil }
        XCTAssertEqual(world.presenter.pageQuestion, .saveEarly)
        XCTAssertEqual(world.savePanel.names, [])
    }

    func testWordsDeletedElsewhereWhileThePageIsClosedStayOffIt() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        say("quartz", in: world)
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        world.endedSessions.transcriptChanged(of: nil)
        world.presenter.expand()
        XCTAssertTrue(world.presenter.text.contains("quartz"), "any session's can have changed")
        world.presenter.collapse()

        world.endedSessions.transcriptChanged(of: "call")
        world.presenter.expand()
        XCTAssertFalse(world.presenter.text.contains("quartz"))
    }

    func testADeletionMissedByTheStreamClosesTheOpenCallBeforeReconnection() async {
        let world = world()
        world.daemon.finishText()
        world.daemon.isFileChanged = true
        tell(world, event(.started))
        say("Morning.", in: world)
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.surface == .ready(hasNote: false) }
        XCTAssertEqual(world.presenter.text, "Morning.")
        XCTAssertTrue(world.presenter.canCopy)

        world.daemon.hasEntry = false
        world.daemon.isReadable = false
        world.status.handle(nil)
        world.endedSessions.apply(nil)
        await settled { !world.presenter.isExpanded }
        XCTAssertFalse(world.presenter.isExpanded)
        XCTAssertNil(world.presenter.page.session)
        XCTAssertNil(world.presenter.surface)
        XCTAssertFalse(world.presenter.canCopy)
        XCTAssertEqual(world.presenter.text, "")
    }

    func testAMissingHistoryEntryShowsTheSavedSessionLinesWithoutItsNote() async {
        let world = world()
        world.daemon.hasEntry = false
        world.daemon.lines = [.init(id: 1, start: 0, text: "Good afternoon.", speakerID: nil)]
        world.daemon.finishText()
        tell(world, event(.started))
        say("Morning.", in: world)
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        await settled { world.presenter.surface == .ready(hasNote: false) && world.presenter.canCopy }
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertEqual(world.presenter.text, "[00:00:00] Good afternoon.")
        XCTAssertNil(world.presenter.session?.entry)
        XCTAssertNil(world.presenter.session?.note)
        XCTAssertEqual(world.daemon.runs, [])
    }

    func testWithoutAnEntryOrSavedLinesTheLiveLinesStay() async {
        let world = world()
        world.daemon.isReadable = false
        tell(world, event(.started))
        tell(world, flow())
        say("Morning.", in: world)
        world.presenter.expand()
        var stopped = event(.stopped, path: "/tmp/unsaved/call.txt", notePending: false)
        stopped.clearEntryID()
        tell(world, stopped)
        await settled { world.presenter.surface == .ready(hasNote: false) }
        XCTAssertEqual(world.presenter.surface, .ready(hasNote: false))
        XCTAssertEqual(world.presenter.text, "[00:00:00] Morning.")
        XCTAssertTrue(world.presenter.canCopy)

        world.endedSessions.transcriptChanged(of: nil)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertTrue(world.presenter.canCopy, "no other session's change says that it is gone")
        world.endedSessions.transcriptChanged(of: "call")
        await settled { !world.presenter.isExpanded }
        XCTAssertFalse(world.presenter.isExpanded, "it was discarded")
    }

    func testANoteFinishedDuringTheNextCallIsSaidAfterIt() async {
        let world = world()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        world.daemon.finishText()
        await settled { world.presenter.surface == .writing(writer: "Claude") }
        await world.clock.pass(seconds: 5)
        await settled { world.daemon.runs.count == 1 }

        for next in ["next", "third"] {
            tell(world, event(.started, of: next))
            if next == "next" { world.endedSessions.all[0].run.apply(world.daemon.reply(to: 1)) }
            await settled { world.endedSessions.all[0].stage == .ready }
            try? await Task.sleep(for: .milliseconds(20))
            tell(world, event(.stopped, transcriptEmpty: true, of: next))
            world.presenter.dismiss()
            XCTAssertEqual(
                world.presenter.surface, next == "next" ? .ready(hasNote: true) : nil, "it is said once")
        }
    }

    func testAChatAndANoteDeletedElsewhereLeaveTheOpenPage() async {
        let daemon = EndedSessionTests.Daemon()
        daemon.finishText()
        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Note", text: "quartz")]
        let key = ChatKey(assistantID: .claudeCode, name: "signing-key")
        var linked: ChatKey? = key
        var chat: Result<[HistoryItem], HistoryFailure> = .success([
            HistoryItem(id: 50, kind: .ask(reply: "quartz"), created: .now, text: "What is it?", status: .success)
        ])
        let page = CallPageModel.stub(
            reader: .stub { try daemon.read($0) }, chats: TranscriptChats { _ in linked },
            results: { _ in daemon.results }, chat: { _ in try chat.get() })
        let call = EndedSession(
            .init(sessionID: "call", entryID: 42, title: "Zoom call", notePending: false),
            afterCall: { nil }, assistant: { .claudeCode }, effects: daemon.effects)
        call.start()
        await settled { call.entry != nil }
        page.show(call, isLast: true)
        page.refresh()
        await settled { page.tabs.items.count == 3 }
        XCTAssertEqual(page.tabs.items.map(\.title), ["Note", "Transcript", "Chat"])
        page.choose(.chat)
        XCTAssertTrue(page.text.contains("quartz"))

        chat = .failure(.offline)
        page.transcriptChanged(of: nil)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertTrue(page.text.contains("quartz"), "a read that fails says nothing")

        (linked, chat, daemon.results) = (nil, .failure(.missing), [])
        page.transcriptChanged(of: "other")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(page.tabs.items.count, 3)
        page.transcriptChanged(of: nil)
        await settled { page.tabs.items.count == 1 }
        XCTAssertEqual(page.tabs.items.map(\.title), ["Transcript"])
        XCTAssertFalse(page.text.contains("quartz"))
    }

    func testAFailedNoteKeepsItsTryAgainAfterAnotherPromptRan() async {
        let daemon = EndedSessionTests.Daemon()
        daemon.finishText()
        let page = CallPageModel.stub(reader: .stub { try daemon.read($0) }, results: { _ in daemon.results })
        let call = EndedSession(
            .init(sessionID: "call", entryID: 42, title: "Zoom call", notePending: true),
            afterCall: { .note }, assistant: { .claudeCode }, effects: daemon.effects)
        call.named = { .claudeCode }
        call.start()
        await settled { call.run.result?.ticket != nil }
        call.run.apply(
            .with {
                $0.ticket = 1
                $0.stage = .failed
                $0.errorCode = .assistantSignedOut
            })
        let failed = call.note
        XCTAssertNotNil(call.failure)
        page.show(call, isLast: true)
        await settled { page.tabs.items.count == 2 }

        let followUp = EndedSession.Prompt(name: "Follow-Up", source: .stored(id: "p1"))
        call.run(followUp)
        await settled { call.run.result?.ticket == 2 }
        call.cancelNote()
        XCTAssertEqual(call.note, failed, "stopping the other prompt doesn't refuse the note")

        call.run(followUp)
        await settled { call.run.result?.ticket == 3 }
        page.show(call, isLast: true)
        page.choose(.note)
        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Follow-Up", text: "Hello.")]
        call.run.apply(daemon.reply(to: 3))
        page.show(call, isLast: true)
        XCTAssertFalse(call.hasNote)
        XCTAssertEqual(call.note, failed)
        await settled { page.tabs.items.count == 3 }
        XCTAssertEqual(page.tabs.items.map(\.title), ["Note", "Follow-Up", "Transcript"])
        XCTAssertEqual(page.tabs.current, .result(1), "the person asked for this one")

        call.retryNote()
        await settled { call.run.result?.ticket == 4 }
        XCTAssertEqual(daemon.runs.last?.source, .callNote(sessionID: "call", assistant: .claudeCode))
        call.run.apply(daemon.reply(to: 4))
        XCTAssertTrue(call.hasNote)
        XCTAssertNil(call.note)
    }

    func testTheNoteCanBeRefusedWhileTheTextWaitsForPower() async {
        let world = world()
        world.daemon.isSavingPower = true
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        await settled { world.presenter.surface == .waitingForPower }
        world.presenter.expand()
        XCTAssertEqual(CallAction.all(for: world.presenter).map(\.kind), [.showInFinder, .resize, .refuseNote])

        world.presenter.cancelNote()
        XCTAssertFalse(CallAction.all(for: world.presenter).contains { $0.kind == .refuseNote })
        await settled { !world.daemon.forgotten.isEmpty }
        XCTAssertEqual(world.daemon.forgotten, ["call"])
    }

    func testANoteThePersonRanIsSaidAfterTheNextCallToo() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.surface == .ready(hasNote: false) }
        world.presenter.expand()
        world.endedSessions.all[0].run(.note)
        await settled { world.presenter.surface == .writing(writer: "Claude") }

        tell(world, event(.started, of: "next"))
        world.endedSessions.all[0].run.apply(world.daemon.reply(to: 1))
        await settled { world.endedSessions.all[0].stage == .ready }
        try? await Task.sleep(for: .milliseconds(20))
        world.presenter.collapse()
        tell(world, event(.stopped, transcriptEmpty: true, of: "next"))
        world.presenter.dismiss()
        XCTAssertEqual(world.presenter.surface, .ready(hasNote: true))
    }

    func testARenamedCallShowsItsNewNameOnTheOpenPage() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        tell(world, flow())
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.page.session?.entry != nil }
        world.daemon.title = "Release plan"
        world.endedSessions.transcriptChanged(of: "call")
        await settled { world.presenter.title == "Release plan" }
        XCTAssertEqual(world.presenter.title, "Release plan")
    }

    func testTheOpenPageDrawsWhatChangedInItsEndedCall() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        tell(world, flow())
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.surface == .ready(hasNote: false) }
        try? await Task.sleep(for: .milliseconds(20))

        var draws = 0
        let change = world.presenter.page.objectWillChange.sink { draws += 1 }
        defer { change.cancel() }
        world.daemon.title = "Release plan"
        world.daemon.text = "Good."
        world.endedSessions.transcriptChanged(of: "call")
        await settled { world.presenter.title == "Release plan" }
        XCTAssertEqual(world.presenter.page.plainText, "Good.")
        XCTAssertGreaterThan(draws, 0)
    }

    func testAPillOpenedUnderThePointerStillLeavesOnceItIsClosed() async {
        let world = world()
        world.daemon.isSavingPower = true
        tell(world, event(.started))
        tell(world, flow())
        tell(world, event(.stopped, path: "/tmp/call.txt"))
        await settled { world.presenter.surface == .waitingForPower }
        await settled { world.clock.waits.contains(.seconds(20)) }
        let waits = world.clock.waits.count
        world.presenter.hover(true)
        world.presenter.expand()
        world.presenter.collapse()

        await settled { world.clock.waits.count > waits }
        XCTAssertEqual(world.clock.waits.last, .seconds(20))
        world.clock.pass()
        await settled { world.presenter.surface == nil }
        XCTAssertNil(world.presenter.surface)
    }

    func testACopySaysHowItWentAndAFailureStaysLonger() async {
        for (notice, words, life) in [
            (CallPresenter.CopyNotice.copied, "Copied", Duration.seconds(2)),
            (.failed, "Aria couldn’t copy the text. Try again.", .seconds(8)),
        ] {
            let world = world()
            world.presenter.note(notice)
            XCTAssertEqual(world.presenter.copyNotice, notice)
            XCTAssertEqual(world.voice.said, [words])
            await settled { !world.clock.waits.isEmpty }
            XCTAssertEqual(world.clock.waits, [life])
            world.clock.pass()
            await settled { world.presenter.copyNotice == nil }
            XCTAssertNil(world.presenter.copyNotice)
        }
    }

    func testAnOfferLeavesAnOpenPageAndTheNoteGoesOn() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        tell(world, flow())
        world.presenter.expand()
        world.status.handle(event(.stopped, path: "/tmp/call.txt"))
        world.status.hear(faceTime)
        world.endedSessions.apply(event(.stopped, path: "/tmp/call.txt"))
        world.presenter.update()
        XCTAssertTrue(world.presenter.isExpanded)
        XCTAssertEqual(world.presenter.surface, .alert(faceTime))

        await settled { world.clock.waits.contains(.seconds(10)) }
        world.clock.pass()
        await settled { world.presenter.surface == .writing(writer: "Claude") }
        XCTAssertEqual(world.presenter.surface, .writing(writer: "Claude"))
        await world.clock.pass(seconds: 5)
        await settled { world.daemon.runs.count == 1 }
        XCTAssertEqual(world.daemon.runs.count, 1)
    }

    func testAReadyCallIsGoneOnceClosedEvenUnderAnOffer() async {
        let world = world()
        world.daemon.finishText()
        tell(world, event(.started))
        world.presenter.expand()
        tell(world, event(.stopped, path: "/tmp/call.txt", notePending: false))
        await settled { world.presenter.surface == .ready(hasNote: false) }
        world.status.hear(faceTime)
        world.presenter.update()

        world.presenter.collapse()
        world.presenter.dismiss()
        XCTAssertNil(world.presenter.surface)
    }

    func testMissingAccessStaysUntilItIsSeen() {
        let world = world()
        tell(world, event(.started))
        tell(
            world,
            .with {
                $0.stage = .failed
                $0.sessionID = "call"
                $0.errorCode = .systemTranscriptionPermissionDenied
            })
        XCTAssertEqual(world.presenter.surface, .problem(.noAccess))
        XCTAssertNil(world.presenter.surface?.life)
        world.presenter.allowAccess()
        XCTAssertNil(world.presenter.surface)
    }
}
