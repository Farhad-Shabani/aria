import Combine
import XCTest

@testable import Aria

@MainActor
final class EndedSessionTests: XCTestCase {
    @MainActor
    final class Daemon {
        struct Run: Equatable {
            let entry: UInt64
            let source: PromptSource
        }

        var hasEntry = true
        /// `false` until the session has written its last words.
        var isReadable = true
        var isGone = false
        var isSavingPower = false
        var failsHistoryOnce = false
        var lostCancels = 0
        var afterCall: EndedSession.Prompt? = .note
        var results: [PromptResult] = []
        var refusal: DaemonFailure?
        var assistant: Aria_Daemon_V1_AssistantId? = .claudeCode
        private(set) var forgotten: [String] = []
        private(set) var runs: [Run] = []
        private(set) var cancelled: [UInt64] = []
        var isFileChanged = false
        var text = "Morning."
        var lines: [SessionTranscript.Line] = []
        var read = HistoryItem.TranscriptRead.whole
        /// The title that history keeps.
        var title: String?
        private var isTextFinal = false

        /// Runs whenever the daemon tells that a transcript changed.
        var tell: () -> Void = {}

        func finishText() {
            isTextFinal = true
            tell()
        }

        func read(_ session: String) throws -> SessionTranscript {
            if isGone { throw DaemonFailure.unavailable }
            guard isReadable else { throw DaemonFailure.refused(.unsavedTranscriptMissing) }
            return SessionTranscript(
                startedAt: .now, duration: 60, lines: lines, speakers: [], isFileChanged: isFileChanged,
                finalPass: isTextFinal ? .done : .waiting)
        }

        /// What Aria keeps for the next time it opens.
        private(set) var keptStops: Set<String> = []
        private lazy var stoppedNotes = openStoppedNotes()

        /// Aria quits, and opens again.
        func relaunch() { stoppedNotes = openStoppedNotes() }

        private func openStoppedNotes() -> StoppedNotes {
            StoppedNotes(
                sessions: keptStops, save: { self.keptStops = $0 },
                cancel: {
                    if self.isGone { throw DaemonFailure.unavailable }
                    if self.lostCancels > 0 {
                        self.lostCancels -= 1
                        throw DaemonFailure.timeout
                    }
                    self.forgotten.append($0)
                }, sleep: { _ in try await Task.sleep(for: .milliseconds(1)) })
        }

        var effects: EndedSession.Effects {
            .init(
                transcript: { try self.read($0) },
                entry: { id in
                    defer { self.failsHistoryOnce = false }
                    if self.isGone { throw HistoryFailure.offline }
                    if self.failsHistoryOnce { throw HistoryFailure.timeout }
                    guard self.hasEntry, id == Self.entry.id else { throw HistoryFailure.missing }
                    var entry = Self.entry
                    entry.title = self.title
                    entry.text = self.text
                    entry.kind = .systemTranscription(transcript: "/tmp/call.txt", read: self.read)
                    return entry
                },
                run: .init(
                    run: {
                        if let refusal = self.refusal { throw refusal }
                        self.runs.append(Run(entry: $0, source: $1))
                        return UInt64(self.runs.count)
                    }, cancel: { self.cancelled.append($0) }),
                results: { _ in self.results },
                stoppedNotes: stoppedNotes,
                isSavingPower: { self.isSavingPower }, sleep: { _ in try await Task.sleep(for: .milliseconds(1)) })
        }

        static var entry: HistoryItem {
            var entry = HistoryItem(id: 42, created: .now, text: "Morning.", status: .success)
            entry.kind = .systemTranscription(transcript: "/tmp/call.txt", read: .whole)
            return entry
        }

        func reply(to ticket: UInt64) -> Aria_Daemon_V1_ChatEvent {
            .with {
                $0.ticket = ticket
                $0.stage = .replied
                $0.text = "Ship on Monday."
            }
        }
    }

    private let source = PromptSource.callNote(sessionID: "call", assistant: .claudeCode)

    private func call(_ daemon: Daemon) -> EndedSession {
        let call = EndedSession(
            .init(sessionID: "call", entryID: Daemon.entry.id, title: "Zoom call", notePending: true),
            afterCall: { daemon.afterCall }, assistant: { .claudeCode }, effects: daemon.effects)
        call.named = { .claudeCode }
        daemon.tell = { [weak call] in call?.transcriptChanged(isNamed: true) }
        return call
    }

    func testThePromptRunsOnlyOnceTheTextIsFinal() async {
        let daemon = Daemon()
        daemon.failsHistoryOnce = true
        let call = call(daemon)
        call.start()
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(daemon.runs, [])

        daemon.finishText()
        await settled { call.run.result?.ticket != nil }
        XCTAssertEqual(daemon.runs, [.init(entry: 42, source: source)])
        XCTAssertFalse(call.hasNote)

        call.run.apply(daemon.reply(to: 1))
        XCTAssertTrue(call.hasNote)
    }

    func testATextThatCantBeReadYetIsNotTakenForTheFinalOne() async {
        let daemon = Daemon()
        daemon.isReadable = false
        let call = call(daemon)
        call.start()
        try? await Task.sleep(for: .milliseconds(10))
        XCTAssertEqual(daemon.runs, [])
        XCTAssertEqual(call.stage, .finishing)

        daemon.isReadable = true
        daemon.finishText()
        await settled { !daemon.runs.isEmpty }
        XCTAssertEqual(daemon.runs.count, 1)
    }

    func testATextThatStaysUnreadableIsNeverSent() async {
        let daemon = Daemon()
        daemon.isReadable = false
        let call = call(daemon)
        call.start()
        try? await Task.sleep(for: .milliseconds(10))
        XCTAssertEqual(call.stage, .finishing, "a slow disk can still bring it")
        daemon.tell()
        await settled { call.stage == .ready }

        XCTAssertEqual(call.stage, .ready, "it is gone")
        XCTAssertEqual(daemon.runs, [])
    }

    func testADaemonThatGoesAwayWhileItFinishesTheTextLeavesTheTextThereIs() async throws {
        let daemon = Daemon()
        let after = EndedSessions(effects: daemon.effects)
        after.afterCall = { .note }
        after.apply(ended)
        let call = try XCTUnwrap(after.last)
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(call.stage, .finishing)

        daemon.isGone = true
        after.apply(nil)
        await settled { call.stage == .ready }
        XCTAssertEqual(call.stage, .ready)
        XCTAssertEqual(daemon.runs, [])
        XCTAssertEqual(after.all.count, 1, "nobody deleted it")
    }

    func testAFinishedCallGetsItsEntryOnceTheDaemonIsBack() async throws {
        let daemon = Daemon()
        let after = EndedSessions(effects: daemon.effects)
        after.apply(ended)
        let call = try XCTUnwrap(after.last)
        daemon.isGone = true
        after.apply(nil)
        await settled { call.stage == .ready }
        XCTAssertNil(call.entry)

        daemon.isGone = false
        after.transcriptChanged(of: nil)
        await settled { call.entry != nil }
        XCTAssertEqual(call.entry?.id, 42, "its page can ask and open the search bar")
    }

    func testStreamLossChecksRetainedTranscriptsOnceUntilReconnection() async throws {
        let daemon = Daemon()
        daemon.finishText()
        var effects = daemon.effects
        let readEntry = effects.entry
        var entries = 0
        var unsavedReads = 0
        effects.entry = {
            entries += 1
            return try await readEntry($0)
        }
        effects.transcript = {
            if $0 == "unsaved" { unsavedReads += 1 }
            return try daemon.read($0)
        }
        let after = EndedSessions(effects: effects)
        after.apply(ended)
        let saved = try XCTUnwrap(after.last)
        var unsaved = ended
        unsaved.sessionID = "unsaved"
        unsaved.clearEntryID()
        unsaved.notePending = false
        after.apply(unsaved)
        await eventually { after.all.allSatisfy { $0.stage == .ready } }
        XCTAssertEqual(after.all.count, 2)

        daemon.text = "Good afternoon."
        daemon.isReadable = false
        after.apply(nil)
        await eventually { saved.entry?.text == daemon.text && after.all.count == 1 }
        XCTAssertEqual(saved.entry?.text, "Good afternoon.")
        XCTAssertEqual(after.all.map(\.id), ["call"])

        for _ in 0..<3 { after.apply(nil) }
        daemon.text = "Good evening."
        after.transcriptChanged(of: nil)
        await eventually { saved.entry?.text == daemon.text }
        XCTAssertEqual(saved.entry?.text, "Good evening.")
        XCTAssertEqual(entries, 3)
        XCTAssertEqual(unsavedReads, 2)
    }

    func testAChangeDuringTheFirstHistoryReadNeverPublishesTheOldWords() async throws {
        for clearsHistory in [false, true] {
            let daemon = Daemon()
            daemon.finishText()
            let gate = Gate()
            var effects = daemon.effects
            let read = effects.entry
            effects.entry = {
                let entry = try await read($0)
                if entry.text == "Morning." { await gate.wait() }
                return entry
            }
            let after = EndedSessions(effects: effects)
            after.apply(ended)
            let call = try XCTUnwrap(after.last)
            var published: [String] = []
            let change = call.$entry.sink { entry in
                if let entry { published.append(entry.text) }
            }
            defer { change.cancel() }
            await gate.reached()

            daemon.hasEntry = !clearsHistory
            daemon.isReadable = !clearsHistory
            daemon.text = "Good afternoon."
            after.transcriptChanged(of: clearsHistory ? nil : call.id)
            gate.open()
            await eventually { call.isGone || call.stage == .ready }
            if clearsHistory {
                XCTAssertTrue(after.all.isEmpty)
                XCTAssertNil(after.last)
                XCTAssertEqual(published, [])
            } else {
                XCTAssertEqual(call.entry?.text, "Good afternoon.")
                XCTAssertEqual(published, ["Good afternoon."])
            }
        }
    }

    func testChangesDuringEveryHistoryReadLeaveTheCallReadyWithoutSendingOldWords() async throws {
        let daemon = Daemon()
        daemon.finishText()
        var effects = daemon.effects
        let read = effects.entry
        weak var changing: EndedSession?
        var changes = 60
        effects.entry = {
            let entry = try await read($0)
            if changes > 0 {
                changes -= 1
                changing?.transcriptChanged(isNamed: false)
            }
            return entry
        }
        let after = EndedSessions(effects: effects)
        after.afterCall = { .note }
        after.named = { _ in .claudeCode }
        after.apply(ended)
        let call = try XCTUnwrap(after.last)
        changing = call
        await eventually { call.stage == .ready || !daemon.runs.isEmpty }
        XCTAssertEqual(call.stage, .ready)
        XCTAssertNil(call.entry)
        XCTAssertNil(call.note)
        XCTAssertEqual(daemon.runs, [])

        changing = nil
        daemon.text = "Good afternoon."
        after.transcriptChanged(of: nil)
        await eventually { call.entry?.text == daemon.text }
        XCTAssertEqual(call.entry?.text, "Good afternoon.")
        XCTAssertEqual(daemon.runs, [])
    }

    func testADeletedTranscriptTakesItsSessionAlong() async {
        let daemon = Daemon()
        daemon.finishText()
        let after = EndedSessions(effects: daemon.effects)
        after.apply(ended)
        await settled { after.last?.stage == .ready }
        XCTAssertNotNil(after.last?.entry)
        after.transcriptChanged(of: "call")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(after.all.count, 1)

        daemon.hasEntry = false
        after.transcriptChanged(of: "call")
        await settled { after.all.isEmpty }
        XCTAssertTrue(after.all.isEmpty)
        XCTAssertNil(after.last)
    }

    func testATranscriptDeletedBeforeItsNoteIsSentIsGoneAndSendsNothing() async {
        let daemon = Daemon()
        daemon.finishText()
        let after = EndedSessions(effects: daemon.effects)
        after.afterCall = { .note }
        after.apply(ended)
        weak var call: EndedSession?
        call = after.last
        await settled { call?.entry != nil }
        XCTAssertNotNil(call?.entry)

        daemon.hasEntry = false
        after.transcriptChanged(of: "call")
        await settled { after.all.isEmpty && call == nil }
        XCTAssertTrue(after.all.isEmpty)
        XCTAssertNil(call, "nothing waits on to send it")
        XCTAssertEqual(daemon.runs, [])
    }

    func testATranscriptDeletedWhileItsNoteIsWrittenStopsTheNoteOutOfThePill() async {
        let daemon = Daemon()
        daemon.finishText()
        let after = EndedSessions(effects: daemon.effects)
        after.afterCall = { .note }
        after.named = { _ in .claudeCode }
        after.apply(ended)
        await settled { after.last?.run.result?.ticket != nil }

        daemon.hasEntry = false
        after.transcriptChanged(of: "call")
        await settled { after.all.isEmpty && !daemon.cancelled.isEmpty }
        XCTAssertTrue(after.all.isEmpty)
        XCTAssertEqual(daemon.cancelled, [1])
        XCTAssertTrue(after.shows(ticket: 1), "the status pill says nothing of its end")
    }

    private var ended: Aria_Daemon_V1_SystemTranscriptionEvent {
        .with {
            $0.stage = .stopped
            $0.sessionID = "call"
            $0.transcriptPath = "/tmp/call.txt"
            $0.entryID = 42
            $0.notePending = true
        }
    }

    func testNothingIsSentUnseenOrAgainstTheSettings() async {
        let daemon = Daemon()
        daemon.finishText()
        let call = call(daemon)
        var named: Aria_Daemon_V1_AssistantId?
        call.named = { named }
        call.start()
        await settled { call.entry != nil }
        try? await Task.sleep(for: .milliseconds(10))
        XCTAssertEqual(daemon.runs, [], "nobody could stop it")

        daemon.afterCall = nil
        named = .claudeCode
        await settled { call.stage == .ready }
        XCTAssertEqual(daemon.runs, [], "the person chose Nothing meanwhile")
        await settled { !daemon.forgotten.isEmpty }
        XCTAssertEqual(daemon.forgotten, ["call"], "choosing a prompt again must not send this call")
    }

    func testItSaysThatItWaitsForLowPowerModeOnlyMeanwhile() async {
        let daemon = Daemon()
        daemon.isSavingPower = true
        let call = call(daemon)
        call.start()
        await settled { call.isWaitingForPower }
        XCTAssertTrue(call.isWaitingForPower)

        daemon.isSavingPower = false
        daemon.finishText()
        await settled { call.stage == .writing }
        XCTAssertFalse(call.isWaitingForPower)
    }

    func testAStopBeforeThePromptHasItsTicketStillReachesIt() async {
        let daemon = Daemon()
        let gate = Gate()
        var effects = daemon.effects.run
        effects.run = { _, _ in
            await gate.wait()
            try Task.checkCancellation()
            return 9
        }
        let run = PromptRunner(effects: effects)
        run.start(source, named: "Note", on: Daemon.entry)
        await gate.reached()
        run.cancel()
        gate.open()
        await settled { !daemon.cancelled.isEmpty }

        XCTAssertEqual(daemon.cancelled, [9])
        XCTAssertNil(run.result)
    }

    func testAVideoAfterACallIsNoCallEvenIfItsStartWasMissed() {
        let after = EndedSessions(effects: Daemon().effects)
        after.follow(.init(sessionID: "call", callName: "Zoom"))
        after.follow(.init(sessionID: "video"))
        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "video"
                $0.transcriptPath = "/tmp/video.txt"
            })
        XCTAssertEqual(after.last?.id, "video")
        XCTAssertEqual(after.last?.title, "Transcript")
    }

    func testAnEarlierSessionsEndLeavesTheOneThatRunsAlone() {
        let after = EndedSessions(effects: Daemon().effects)
        for sessionID in ["old", "new"] {
            after.apply(
                .with {
                    $0.stage = .started
                    $0.sessionID = sessionID
                })
            after.follow(.init(sessionID: sessionID, callName: sessionID == "old" ? "Zoom" : nil))
        }
        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "old"
                $0.transcriptPath = "/tmp/old.txt"
            })
        XCTAssertEqual(after.all.map(\.title), ["Zoom call"])
        XCTAssertNil(after.last, "the live lines are the new session's")
        XCTAssertTrue(after.isAwaitingEnd)
    }

    func testStoppingAWritingNoteCancelsItAndKeepsTheText() async {
        let daemon = Daemon()
        daemon.finishText()
        daemon.lostCancels = 2
        let call = call(daemon)
        call.start()
        await settled { call.run.result?.ticket != nil }

        call.cancelNote()
        await settled { !daemon.forgotten.isEmpty }

        XCTAssertEqual(daemon.cancelled, [1])
        XCTAssertEqual(daemon.forgotten, ["call"], "the daemon owes it no more")
        XCTAssertEqual(call.stage, .ready)
        XCTAssertFalse(call.hasNote)
        XCTAssertNotNil(call.entry)
    }

    func testAFailedNoteSaysWhyAndCanBeTriedAgain() async {
        let daemon = Daemon()
        daemon.finishText()
        let call = call(daemon)
        call.start()
        await settled { call.run.result?.ticket != nil }
        call.run.apply(
            .with {
                $0.ticket = 1
                $0.stage = .failed
                $0.errorCode = .assistantSignedOut
            })
        XCTAssertEqual(call.failure?.message, "The assistant is signed out. Sign in, then try again.")
        XCTAssertFalse(call.hasNote)
        XCTAssertTrue(PromptRun.Failure(code: .historyChanged).canRetry)

        call.retryNote()
        await settled { daemon.runs.count == 2 }
        call.run.apply(daemon.reply(to: 2))
        XCTAssertTrue(call.hasNote)

        call.run(.init(name: "Follow-Up", source: .stored(id: "p1")))
        await settled { daemon.runs.count == 3 }
        call.cancelNote()
        XCTAssertTrue(call.hasNote, "the first note is still saved")
    }

    func testAMissingEntryLeavesOnlyTheSessionTextAndNeverGetsANote() async {
        let daemon = Daemon()
        daemon.hasEntry = false
        daemon.finishText()
        let call = call(daemon)
        call.start()
        await eventually { call.stage == .ready || call.isGone }

        XCTAssertFalse(call.isGone)
        XCTAssertEqual(call.stage, .ready)
        XCTAssertNil(call.entry)
        XCTAssertNil(call.note)
        XCTAssertEqual(daemon.runs, [])

        daemon.isReadable = false
        call.transcriptChanged(isNamed: false)
        await eventually { call.isGone }
        XCTAssertTrue(call.isGone)
    }

    func testOnlyWhatTheDaemonOwesGetsANote() {
        for notePending in [true, false] {
            let after = EndedSessions(effects: Daemon().effects)
            after.afterCall = { .note }
            after.apply(
                .with {
                    $0.stage = .started
                    $0.sessionID = "call"
                })
            after.apply(
                .with {
                    $0.stage = .flowChanged
                    $0.sessionID = "call"
                    $0.flow.sessionID = "call"
                    if notePending { $0.flow.callName = "Zoom" }
                })
            // The flow of an ended session no longer names the call.
            after.apply(
                .with {
                    $0.stage = .flowChanged
                    $0.sessionID = "call"
                    $0.flow.sessionID = "call"
                    $0.flow.ended = true
                })
            after.apply(
                .with {
                    $0.stage = .stopped
                    $0.sessionID = "call"
                    $0.transcriptPath = "/tmp/call.txt"
                    $0.notePending = notePending
                })
            XCTAssertEqual(
                after.last?.prompt, notePending ? .init(name: "Note") : nil,
                "a video's words stay on the Mac")
            XCTAssertEqual(after.last?.title, notePending ? "Zoom call" : "Transcript")
        }
    }

    func testANoteOwedFromBeforeAriaOpenedIsWrittenInItsTurn() async throws {
        let daemon = Daemon()
        daemon.finishText()
        let owed = OwedNote(
            sessionID: "earlier", entryID: 42, callName: "Zoom", endedAt: .now.addingTimeInterval(-3_600))
        var isLocked = true
        let after = EndedSessions(
            effects: daemon.effects,
            owedNotes: {
                defer { isLocked = false }
                if isLocked { throw DaemonFailure.refused(.historyUnavailable) }
                return [owed]
            })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.named = { _ in .claudeCode }
        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "now"
                $0.transcriptPath = "/tmp/now.txt"
            })
        var shown: String?
        after.named = { shown == $0 ? .claudeCode : nil }
        after.adoptOwedNotes()
        await settled { after.all.count == 2 }
        XCTAssertEqual(after.all.map(\.id), ["earlier", "now"])
        XCTAssertEqual(after.last?.id, "now", "the live lines are still the last session's")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(daemon.runs, [], "nobody saw it yet")

        shown = "earlier"
        await settled { !daemon.runs.isEmpty }
        XCTAssertEqual(daemon.runs, [.init(entry: 42, source: .callNote(sessionID: "earlier", assistant: .claudeCode))])
        XCTAssertEqual(
            after.all.map(\.transcriptFile), [URL(filePath: "/tmp/call.txt"), URL(filePath: "/tmp/now.txt")],
            "each call has its own file")
    }

    func testASessionKnownFromItsOwedNoteIsStillTheOneThatJustEnded() async {
        let daemon = Daemon()
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: "Zoom", endedAt: .now)
        let after = EndedSessions(effects: daemon.effects, owedNotes: { [owed] })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.named = { _ in .claudeCode }
        after.apply(
            .with {
                $0.stage = .started
                $0.sessionID = "call"
            })
        daemon.tell = { after.transcriptChanged(of: "call") }
        after.adoptOwedNotes()
        await settled { !after.all.isEmpty }

        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.notePending = true
            })
        XCTAssertEqual(after.last?.id, "call")
        XCTAssertEqual(after.all.count, 1)

        daemon.finishText()
        await settled { !daemon.runs.isEmpty }
        try? await Task.sleep(for: .milliseconds(10))
        XCTAssertEqual(daemon.runs.count, 1, "it is sent once")
    }

    func testANoteTheDaemonLostGoesOnOnceItIsBackUnlessThePersonStoppedIt() async throws {
        let daemon = Daemon()
        daemon.finishText()
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: "Zoom", endedAt: .now)
        let after = EndedSessions(effects: daemon.effects, owedNotes: { [owed] })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.named = { _ in .claudeCode }
        after.apply(ended)
        let call = try XCTUnwrap(after.last)
        await settled { call.run.result?.ticket != nil }
        call.run.apply(nil)
        XCTAssertNotNil(call.failure)

        after.adoptOwedNotes()
        await settled { daemon.runs.count == 2 }
        XCTAssertNil(call.failure)
        XCTAssertEqual(call.stage, .writing)

        call.cancelNote()
        await settled { daemon.forgotten == ["call"] }
        after.adoptOwedNotes()
        await settled { daemon.forgotten.count == 2 }
        XCTAssertEqual(daemon.forgotten, ["call", "call"], "the first try may never have arrived")
        XCTAssertEqual(daemon.runs.count, 2)
    }

    func testANoteStoppedWhileTheDaemonWasGoneStaysStoppedAfterAriaQuits() async throws {
        let daemon = Daemon()
        daemon.finishText()
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: "Zoom", endedAt: .now)
        func open() -> EndedSessions {
            let after = EndedSessions(effects: daemon.effects, owedNotes: { [owed] })
            after.afterCall = { .note }
            after.assistant = { .claudeCode }
            after.named = { _ in .claudeCode }
            return after
        }
        let before = open()
        before.named = { _ in nil }
        before.apply(ended)
        let call = try XCTUnwrap(before.last)
        await settled { call.stage == .naming }
        daemon.isGone = true
        call.cancelNote()
        XCTAssertEqual(daemon.keptStops, ["call"])
        try? await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(daemon.forgotten, [])

        daemon.isGone = false
        daemon.relaunch()
        let after = open()
        after.adoptOwedNotes()
        await settled { !daemon.forgotten.isEmpty }
        XCTAssertEqual(daemon.forgotten, ["call"])
        XCTAssertEqual(daemon.keptStops, [], "the daemon knows")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertTrue(after.all.isEmpty)
        XCTAssertEqual(daemon.runs, [])
    }

    func testARefusalNeverStopsANoteThePersonAskedForSince() async {
        let daemon = Daemon()
        daemon.finishText()
        daemon.isGone = false
        let call = call(daemon)
        call.start()
        await settled { call.run.result?.ticket != nil }
        daemon.lostCancels = 1_000
        call.cancelNote()
        XCTAssertEqual(daemon.keptStops, ["call"])
        call.run(.note)
        XCTAssertEqual(daemon.keptStops, [])
        try? await Task.sleep(for: .milliseconds(20))
        daemon.lostCancels = 0
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(daemon.forgotten, [])
    }

    func testOnlyTheOwedNoteDropsItsStop() async throws {
        let namesake = EndedSession.Prompt(name: "Note", source: .stored(id: "p1"))
        for (afterCall, asked, drops) in [
            (EndedSession.Prompt.note, namesake, false), (.note, .note, true),
            (namesake, .note, false), (namesake, namesake, false),
        ] {
            for isInSearchBar in [false, true] {
                let daemon = Daemon()
                daemon.finishText()
                let after = EndedSessions(effects: daemon.effects)
                after.afterCall = { afterCall }
                after.named = { _ in .claudeCode }
                after.apply(ended)
                let call = try XCTUnwrap(after.last)
                await settled { call.run.result?.ticket != nil }
                daemon.lostCancels = 1_000
                call.cancelNote()
                XCTAssertEqual(daemon.keptStops, ["call"])
                if isInSearchBar {
                    let controller = PaletteController.stub(endedSessions: after)
                    controller.model.attach(Daemon.entry)
                    if asked == .note {
                        controller.choose(.command(.builtInNote))
                    } else {
                        controller.runPrompt("p1", on: Daemon.entry)
                    }
                } else {
                    call.run(asked)
                }
                XCTAssertEqual(
                    daemon.keptStops, drops ? [] : ["call"], "\(asked) after \(afterCall), \(isInSearchBar)")
                daemon.lostCancels = 0
            }
        }
    }

    func testAFailedNoteGoesOnceTheSearchBarWroteIt() async throws {
        let daemon = Daemon()
        daemon.finishText()
        let after = EndedSessions(effects: daemon.effects)
        after.afterCall = { .note }
        after.named = { _ in .claudeCode }
        after.apply(ended)
        let call = try XCTUnwrap(after.last)
        await settled { call.run.result?.ticket != nil }
        call.run.apply(nil)
        XCTAssertNotNil(call.note)

        let controller = PaletteController.stub(endedSessions: after)
        for name in ["Follow-Up", "Note"] {
            daemon.results.append(PromptResult(id: 1, created: .now, promptName: name, text: "Ship."))
            controller.promptRun.show(saved: daemon.results.last!, on: Daemon.entry)
            await settled { name == "Note" && call.note == nil }
            XCTAssertEqual(call.note == nil, name == "Note", name)
        }
        XCTAssertTrue(call.hasNote)
    }

    func testANoteUnderWayWaitsForNothingAndOneWrittenMeanwhileIsReady() async throws {
        let daemon = Daemon()
        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Note", text: "Ship.")]
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: nil, endedAt: .now, writer: .codex)
        let after = EndedSessions(effects: daemon.effects, owedNotes: { [owed] })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.adoptOwedNotes()
        await settled { daemon.runs.count == 1 }
        let call = try XCTUnwrap(after.all.first)
        XCTAssertEqual(call.writer, .codex, "it has the text, whatever the settings say now")
        XCTAssertEqual(
            daemon.runs, [.init(entry: 42, source: .callNote(sessionID: "call", assistant: nil))],
            "it starts nothing by itself")
        call.run.apply(nil)

        daemon.refusal = .refused(.sessionChanged)
        after.adoptOwedNotes()
        await settled { call.hasNote }
        XCTAssertTrue(call.hasNote)
        XCTAssertNil(call.note)
        XCTAssertEqual(call.stage, .ready)
    }

    func testANoteWhoseRunFailedMeanwhileWaitsForThePerson() async throws {
        let daemon = Daemon()
        daemon.refusal = .refused(.sessionChanged)
        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Follow-Up", text: "Hello.")]
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: nil, endedAt: .now, writer: .codex)
        let after = EndedSessions(effects: daemon.effects, owedNotes: { [owed] })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.adoptOwedNotes()
        await settled { after.all.first?.stage == .ready }
        let call = try XCTUnwrap(after.all.first)
        XCTAssertNotNil(call.failure)

        daemon.refusal = nil
        call.retryNote()
        await settled { !daemon.runs.isEmpty }
        XCTAssertEqual(daemon.runs, [.init(entry: 42, source: source)])
    }

    func testANoteLostWithTheStreamIsReadyOnlyIfTheDaemonWroteIt() async throws {
        let daemon = Daemon()
        let owed = OwedNote(sessionID: "call", entryID: 42, callName: nil, endedAt: .now, writer: .claudeCode)
        var stillOwed = [owed]
        let after = EndedSessions(effects: daemon.effects, owedNotes: { stillOwed })
        after.afterCall = { .note }
        after.assistant = { .claudeCode }
        after.named = { _ in .claudeCode }
        after.adoptOwedNotes()
        await settled { daemon.runs.count == 1 }
        let call = try XCTUnwrap(after.all.first)
        call.run.apply(nil)

        stillOwed = []
        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Follow-Up", text: "Hello.")]
        after.adoptOwedNotes()
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertNotNil(call.failure, "its run failed, whatever else ran on the call")

        daemon.results = [PromptResult(id: 1, created: .now, promptName: "Note", text: "Ship.")]
        after.adoptOwedNotes()
        await settled { call.hasNote }
        XCTAssertTrue(call.hasNote)
        XCTAssertNil(call.failure)
        XCTAssertNil(call.note)
    }

    func testWithHistoryOffNoPromptRunsAfterACall() {
        var settings = Aria_Daemon_V1_Settings()
        settings.historyEnabled = true
        XCTAssertEqual(AfterCallPrompt.prompt(in: settings), .note)
        settings.historyEnabled = false
        XCTAssertNil(AfterCallPrompt.prompt(in: settings), "the note would have no entry to go under")
    }

    func testTheChosenPromptRunsAndARemovedOneRunsNothing() {
        let polish = Aria_Daemon_V1_Prompt.with {
            $0.id = "p1"
            $0.name = "Follow-Up"
        }
        for choice in [AfterCallPrompt.stored(id: "p1"), .stored(id: "none"), .nothing, .builtInNote] {
            XCTAssertEqual(AfterCallPrompt(choice.wire), choice)
        }
        XCTAssertEqual(AfterCallPrompt(""), .builtInNote, "an older daemon says nothing")
        XCTAssertEqual(AfterCallPrompt.stored(id: "p1").name(among: [polish]), "Follow-Up")
        XCTAssertNil(AfterCallPrompt.stored(id: "p1").name(among: []))
        XCTAssertNil(AfterCallPrompt.nothing.name(among: [polish]))
    }
}

extension EndedSession.Prompt {
    static let note = Self(name: PromptSource.builtInNoteTitle, source: .builtInNote)
}
