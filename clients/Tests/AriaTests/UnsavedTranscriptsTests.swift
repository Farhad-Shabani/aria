import CryptoKit
import XCTest

@testable import Aria

@MainActor
final class UnsavedTranscriptsTests: XCTestCase {
    /// A daemon and a file system that keep the unsaved transcripts in memory.
    @MainActor
    final class Fake {
        var listed: [UnsavedTranscript]
        var isHistoryFull = false
        var unsavedDir = URL(filePath: "/Users/me/.aria/unsaved", directoryHint: .isDirectory)
        var discardFailure: DaemonFailure?
        var exportFailure: Error?
        var text: UnsavedTranscriptText = .whole("[00:00:01] heard")
        var readFailure: DaemonFailure?
        var holdsExport = false
        var heldExport: CheckedContinuation<Void, Never>?
        var lists = 0
        var listFails = false
        var exports: [(name: String, destination: URL)] = []
        static let copied = Data("copy".utf8)
        var discards: [Data?] = []
        var finalPass: SessionTranscript.FinalPass? = .done
        var replacing: [Replacement] = []
        var sessions: [SavedSession] = []
        var isStorageOpen = true
        /// By session ID.
        var sessionFailures: [String: DaemonFailure] = [:]
        /// Keeps Aria from finishing sessions by itself.
        var isRecording = true
        var finishes: [String] = []
        /// Lists left before the daemon is done finishing.
        var listsUntilFinished: Int?
        var seenDeadlines: [[String]] = []
        var queries: [String] = []
        /// Holds the answer to a list with this query.
        var held: (query: String, gate: Gate)?

        init(_ listed: [UnsavedTranscript]) { self.listed = listed }

        var effects: UnsavedTranscripts.Effects {
            .init(
                list: { seen, query in
                    self.lists += 1
                    self.seenDeadlines.append(seen)
                    self.queries.append(query)
                    if let held = self.held, held.query == query { await held.gate.wait() }
                    if self.listFails { throw DaemonFailure.refused(.historyUnavailable) }
                    if let left = self.listsUntilFinished {
                        self.listsUntilFinished = left - 1
                        if left == 1 { self.sessions.removeAll(where: \.isFinishing) }
                    }
                    return UnsavedTranscriptList(
                        transcripts: self.listed, isHistoryFull: self.isHistoryFull, unsavedDir: self.unsavedDir,
                        sessions: self.isStorageOpen ? self.sessions : nil,
                        matching: query.isEmpty ? [] : ["\(query).txt"])
                },
                discard: { transcript, copied in
                    self.discards.append(copied)
                    if let failure = self.discardFailure { throw failure }
                    self.listed.removeAll { $0.name == transcript.name }
                },
                read: { _ in
                    if let failure = self.readFailure { throw failure }
                    return self.text
                },
                export: { transcript, destination, replacing in
                    self.replacing.append(replacing)
                    if self.holdsExport { await withCheckedContinuation { self.heldExport = $0 } }
                    if let failure = self.exportFailure { throw failure }
                    self.exports.append((transcript.name, destination))
                    return Self.copied
                },
                finish: { session in
                    self.finishes.append(session.id)
                    try self.check(session)
                    for index in self.sessions.indices where self.sessions[index].id == session.id {
                        self.sessions[index].state = .finishing
                    }
                },
                restore: { session in
                    try self.check(session)
                    self.sessions.removeAll { $0.id == session.id }
                },
                finalPass: { _ in
                    guard let finalPass = self.finalPass else { throw DaemonFailure.unavailable }
                    return finalPass
                },
                retryFinalPass: { session in
                    try self.check(session)
                    self.sessions.removeAll { $0.id == session.id }
                },
                delete: { session in
                    try self.check(session)
                    self.sessions.removeAll { $0.id == session.id }
                })
        }

        private func check(_ session: SavedSession) throws {
            guard let failure = sessionFailures[session.id] else { return }
            if failure == .refused(.unsavedTranscriptMissing) { sessions.removeAll { $0.id == session.id } }
            throw failure
        }
    }

    private static func transcript(_ name: String) -> UnsavedTranscript {
        UnsavedTranscript(
            name: name, path: URL(filePath: "/Users/me/.aria/unsaved/\(name)"),
            startedAt: Date(timeIntervalSince1970: 100), duration: 60)
    }

    private static func session(
        _ id: String, _ state: SavedSession.State, audioDeadline: Date? = nil, hasFinishFailed: Bool = true
    ) -> SavedSession {
        SavedSession(
            id: id, startedAt: Date(timeIntervalSince1970: 100), state: state, audioDeadline: audioDeadline,
            hasFinishFailed: hasFinishFailed)
    }

    private func refreshed(_ fake: Fake) async -> UnsavedTranscripts {
        let unsaved = UnsavedTranscripts(effects: fake.effects, finishingInterval: .milliseconds(1))
        unsaved.isRecording = { fake.isRecording }
        await unsaved.refresh()
        return unsaved
    }

    private func waitUntil(_ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<1_000 {
            if condition() { return }
            await Task.yield()
        }
        XCTFail("State did not settle", file: file, line: line)
    }

    func testAReadThatThePageCancelledIsNoFailure() async {
        let fake = Fake([Self.transcript("a.txt")])
        fake.readFailure = .refused(.unsavedTranscriptMissing)
        let unsaved = await refreshed(fake)

        let read = Task { await unsaved.text(of: Self.transcript("a.txt")) }
        read.cancel()

        let text = await read.value
        XCTAssertNil(text)
        XCTAssertNil(unsaved.error)
    }

    func testRefreshingListsTheTranscriptsAndWhetherHistoryIsFull() async {
        let fake = Fake([Self.transcript("a.txt"), Self.transcript("b.txt")])
        fake.isHistoryFull = true

        let unsaved = await refreshed(fake)

        XCTAssertEqual(unsaved.transcripts.map(\.name), ["a.txt", "b.txt"])
        XCTAssertTrue(unsaved.isHistoryFull)
    }

    func testSeenDeadlinesGoWithTheNextListOnceAndAgainOnlyAfterAFailure() async {
        let deadline = Date(timeIntervalSince1970: 1_000)
        let first = Self.session("a", .interrupted, audioDeadline: deadline)
        let second = Self.session("b", .passFailed, audioDeadline: deadline)
        let fake = Fake([])
        fake.sessions = [first, second]
        let unsaved = await refreshed(fake)
        fake.listFails = true

        for session in [
            first, second, Self.session("c", .interrupted), Self.session("d", .missing, audioDeadline: deadline),
        ] {
            unsaved.sawDeadline(of: session)
        }
        await waitUntil { fake.lists == 2 && unsaved.listFailure != nil }
        fake.listFails = false
        await unsaved.refresh()
        unsaved.sawDeadline(of: first)
        await unsaved.refresh()

        XCTAssertEqual(fake.seenDeadlines, [[], ["a", "b"], ["a", "b"], []])
    }

    func testASearchAsksOnceThePersonPausesAndDropsAnOlderAnswer() async {
        let fake = Fake([Self.transcript("budget.txt")])
        let unsaved = UnsavedTranscripts(effects: fake.effects, searchDelay: .milliseconds(20))
        unsaved.search("bud")
        unsaved.search("budget")
        for _ in 0..<200 where unsaved.matches.query.isEmpty { try? await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(unsaved.matches, UnsavedMatches(query: "budget", names: ["budget.txt"]))
        XCTAssertEqual(fake.queries, ["budget"])

        let gate = Gate()
        fake.held = ("old", gate)
        unsaved.search("old")
        await gate.reached()
        unsaved.search("")
        fake.listed = []
        gate.open()
        await waitUntil { unsaved.transcripts.isEmpty }
        XCTAssertEqual(unsaved.matches.query, "budget")

        unsaved.search(String(repeating: "a", count: HistoryState.maximumQueryBytes + 1))
        await unsaved.refresh()
        XCTAssertEqual(fake.queries.last, "", "the daemon would refuse the whole list")
    }

    func testAListThatFailsKeepsTheTranscriptsAndSaysSoUntilOneComesBack() async {
        let fake = Fake([Self.transcript("a.txt")])
        let unsaved = await refreshed(fake)
        fake.listFails = true

        await unsaved.refresh()
        let failure = unsaved.listFailure
        fake.listFails = false
        await unsaved.refresh()

        XCTAssertEqual(failure, "Aria couldn’t list your unsaved transcripts. Try again.")
        XCTAssertNil(unsaved.listFailure)
        XCTAssertEqual(unsaved.transcripts.map(\.name), ["a.txt"])
    }

    func testADiscardThatFailsKeepsTheTranscriptAndSaysWhy() async {
        for (failure, message, refreshes) in [
            (
                DaemonFailure.refused(.historyUnavailable),
                "Aria can’t discard this transcript until history opens. Try again later.", false
            ),
            (.unavailable, DaemonFailure.offlineMessage, false),
            (.refused(.unsavedTranscriptMissing), UnsavedTranscripts.goneNotice, true),
        ] {
            let fake = Fake([Self.transcript("a.txt")])
            fake.discardFailure = failure
            let unsaved = await refreshed(fake)

            let discarded = await unsaved.discard(Self.transcript("a.txt"))

            XCTAssertFalse(discarded, message)
            XCTAssertEqual(unsaved.error, message)
            if refreshes {
                await waitUntil { fake.lists == 2 }
            } else {
                XCTAssertEqual(unsaved.transcripts.map(\.name), ["a.txt"], message)
            }
        }
    }

    func testOnlyASessionEndingRefreshesTheList() async {
        let fake = Fake([])
        let unsaved = UnsavedTranscripts(effects: fake.effects)

        unsaved.handle(.with { $0.stage = .started })
        unsaved.handle(.with { $0.stage = .segmentTranscribed })
        unsaved.handle(nil)
        unsaved.handle(.with { $0.stage = .stopped })
        unsaved.handle(.with { $0.stage = .failed })
        await waitUntil { fake.lists == 2 }

        for _ in 0..<10 { await Task.yield() }
        XCTAssertEqual(fake.lists, 2)
    }

    func testSavingACopiesTheFileThenDiscardsTheTranscript() async {
        let fake = Fake([Self.transcript("a.txt")])
        let unsaved = await refreshed(fake)
        let destination = URL(filePath: "/Users/me/Documents/a.txt")

        let isDiscarded = await unsaved.save(Self.transcript("a.txt"), to: destination)

        XCTAssertTrue(isDiscarded)
        XCTAssertEqual(fake.exports.map(\.name), ["a.txt"])
        XCTAssertEqual(fake.exports.map(\.destination), [destination])
        XCTAssertEqual(unsaved.transcripts, [])
        XCTAssertEqual(fake.listed, [])
        XCTAssertEqual(fake.discards, [Fake.copied], "only the text that was copied goes")

        await unsaved.discard(Self.transcript("a.txt"))
        XCTAssertEqual(fake.discards, [Fake.copied, nil])
    }

    func testSaveWhenReadyWaitsForTheFinalText() async {
        var call = Self.transcript("call.txt")
        call.sessionID = "call"
        let fake = Fake([call, Self.transcript("other.txt")])
        fake.finalPass = .waiting
        let unsaved = await refreshed(fake)
        let destination = URL(filePath: "/Users/me/Documents/call.txt")
        let isImproving = await unsaved.isImproving(call)
        XCTAssertTrue(isImproving)
        let isOtherImproving = await unsaved.isImproving(Self.transcript("other.txt"))
        XCTAssertFalse(isOtherImproving)

        unsaved.saveWhenReady(call, to: destination)
        await unsaved.refresh()
        fake.finalPass = nil
        await unsaved.refresh()
        XCTAssertEqual(fake.exports.map(\.name), [], "a daemon that is gone doesn't say that it is ready")
        XCTAssertEqual(unsaved.waitingSaves["call.txt"]?.destination, destination)
        XCTAssertEqual(unsaved.saveNote(on: call), "saves when ready")

        fake.finalPass = .done
        await unsaved.refresh()
        XCTAssertEqual(fake.exports.map(\.destination), [destination])
        XCTAssertEqual(fake.replacing, [.only(nil)], "nobody agreed to replace a file")
        XCTAssertEqual(fake.listed.map(\.name), ["other.txt"])
        XCTAssertEqual(unsaved.waitingSaves, [:])
        await unsaved.refresh()
        XCTAssertEqual(fake.exports.count, 1)
    }

    func testTwoWaitingSavesNeverShareAPlace() async {
        let calls = ["a", "b", "c"].map { id in
            var call = Self.transcript("\(id).txt")
            call.sessionID = id
            return call
        }
        let fake = Fake(calls)
        fake.finalPass = .waiting
        let unsaved = await refreshed(fake)
        for name in ["Call.txt", "call.txt", "Call.txt"] {
            unsaved.saveWhenReady(
                calls[unsaved.waitingSaves.count], to: URL(filePath: "/Users/me/Documents/\(name)"))
        }
        XCTAssertEqual(
            calls.map { unsaved.waitingSaves[$0.name]?.destination.lastPathComponent },
            ["Call.txt", "call 2.txt", "Call 3.txt"])

        unsaved.saveWhenReady(calls[0], to: URL(filePath: "/Users/me/Documents/Call.txt"))
        XCTAssertEqual(unsaved.waitingSaves["a.txt"]?.destination.lastPathComponent, "Call.txt", "its own place")
    }

    func testATextAriaCouldNotImproveStaysWithItsAudio() async {
        var call = Self.transcript("call.txt")
        call.sessionID = "call"
        let fake = Fake([call])
        fake.finalPass = .waiting
        let unsaved = await refreshed(fake)
        unsaved.saveWhenReady(call, to: URL(filePath: "/Notes/call.txt"))
        fake.finalPass = .failed
        await unsaved.refresh()

        XCTAssertEqual(fake.exports.map(\.name), [])
        XCTAssertEqual(fake.discards, [])
        XCTAssertEqual(unsaved.waitingSaves, [:])
        XCTAssertEqual(unsaved.saveNote(on: call), "not saved, couldn’t improve")
        fake.finalPass = .done
        await unsaved.refresh()
        XCTAssertEqual(fake.exports.map(\.name), [], "the person chooses again")
        unsaved.saveWhenReady(call, to: URL(filePath: "/Notes/call.txt"))
        XCTAssertEqual(unsaved.saveNote(on: call), "saves when ready")
    }

    func testASaveAfterAWaitReplacesOnlyTheFileThePersonSaw() async throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appending(path: UUID().uuidString)
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: folder) }
        let place = folder.appending(path: "Call.txt")
        func save(_ text: String, replacing: FileMark?) async throws {
            _ = try await UnsavedTranscripts.Effects.write(to: place, replacing: .only(replacing)) { receive in
                try receive(Data(text.utf8))
            }
        }
        func text(_ name: String) throws -> String {
            try String(contentsOf: folder.appending(path: name), encoding: .utf8)
        }

        try await save("first", replacing: nil)
        try await save("second", replacing: nil)
        try await save("third", replacing: nil)
        XCTAssertEqual(
            try ["Call.txt", "Call 2.txt", "Call 3.txt"].map(text), ["first", "second", "third"])

        let seen = FileMark(at: place)
        try await save("agreed", replacing: seen)
        XCTAssertEqual(try text("Call.txt"), "agreed")
        try await save("late", replacing: seen)
        XCTAssertEqual(try text("Call.txt"), "agreed", "this is another file now")
        XCTAssertEqual(try text("Call 4.txt"), "late")
    }

    func testATranscriptDiscardedMeanwhileIsNeverSaved() async {
        var call = Self.transcript("call.txt")
        call.sessionID = "call"
        let fake = Fake([call])
        fake.finalPass = .waiting
        let unsaved = await refreshed(fake)
        unsaved.saveWhenReady(call, to: URL(filePath: "/Notes/call.txt"))
        await unsaved.discard(call)
        fake.finalPass = .done
        await unsaved.refresh()
        XCTAssertEqual(fake.exports.map(\.name), [])
        XCTAssertEqual(unsaved.waitingSaves, [:])
    }

    func testACopyAriaRefusesKeepsTheTranscriptAndSaysWhy() async {
        for (failure, message) in [
            (
                DaemonFailure.refused(.invalidRequest),
                "Aria uses that file for its own transcripts. Choose another place."
            ),
            (.refused(.busy), "Aria is writing to that file now. Choose another place."),
            (.refused(.historyUnavailable), "Aria can’t save this transcript right now. Try again later."),
            (.unavailable, DaemonFailure.offlineMessage),
            (.timeout, "Aria couldn’t save the transcript there. Choose another place."),
            (.refused(.unsavedTranscriptMissing), UnsavedTranscripts.goneNotice),
        ] {
            let fake = Fake([Self.transcript("a.txt")])
            fake.exportFailure = failure
            let unsaved = await refreshed(fake)

            let isDiscarded = await unsaved.save(Self.transcript("a.txt"), to: URL(filePath: "/Notes/a.txt"))

            XCTAssertFalse(isDiscarded, message)
            XCTAssertEqual(unsaved.error, message)
            XCTAssertEqual(fake.listed.map(\.name), ["a.txt"], message)
        }
    }

    func testACopyWhoseDiscardFailsSaysTheCopyIsMade() async {
        for (failure, message, refreshes) in [
            (
                DaemonFailure.unavailable,
                "Aria saved a copy but couldn’t remove this one. Click **Discard** to remove it. "
                    + DaemonFailure.offlineMessage, false
            ),
            (
                .refused(.historyUnavailable),
                "Aria saved a copy. Click **Discard** to remove this one once history opens.", false
            ),
            (
                .refused(.unsavedTranscriptMissing),
                "Aria saved a copy. This transcript changed since, so Aria left it.", true
            ),
        ] {
            let fake = Fake([Self.transcript("a.txt")])
            fake.discardFailure = failure
            let unsaved = await refreshed(fake)

            let discarded = await unsaved.save(Self.transcript("a.txt"), to: URL(filePath: "/Notes/a.txt"))

            XCTAssertFalse(discarded, message)
            XCTAssertEqual(unsaved.error, message)
            if refreshes {
                XCTAssertEqual(fake.exports.count, 1)
                await waitUntil { fake.lists == 2 }
            } else {
                XCTAssertEqual(unsaved.transcripts.map(\.name), ["a.txt"], message)
            }
        }
    }

    func testANewCopyIsWholeAndPrivateAndASecondReplacesIt() async throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appending(path: UUID().uuidString)
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: folder) }
        let destination = folder.appending(path: "a.txt")

        let hash = try await UnsavedTranscripts.Effects.write(to: destination) { receive in
            try receive(Data("[00:00:01] first ".utf8))
            try receive(Data("[00:00:02] second".utf8))
        }
        let first = try String(contentsOf: destination, encoding: .utf8)
        let mode = try files.attributesOfItem(atPath: destination.path)[.posixPermissions] as? Int
        _ = try await UnsavedTranscripts.Effects.write(to: destination) { receive in
            try receive(Data("[00:00:01] again".utf8))
        }

        XCTAssertEqual(first, "[00:00:01] first [00:00:02] second")
        XCTAssertEqual(mode, 0o600)
        XCTAssertEqual(hash, Data(SHA256.hash(data: Data(first.utf8))))
        XCTAssertEqual(try String(contentsOf: destination, encoding: .utf8), "[00:00:01] again")
    }

    func testAnExportThatFailsPartwayLeavesNoFile() async throws {
        let files = FileManager.default
        let folder = files.temporaryDirectory.appending(path: UUID().uuidString)
        try files.createDirectory(at: folder, withIntermediateDirectories: true)
        defer { try? files.removeItem(at: folder) }
        let destination = folder.appending(path: "a.txt")

        do {
            _ = try await UnsavedTranscripts.Effects.write(to: destination) { receive in
                try receive(Data("[00:00:01] first".utf8))
                throw DaemonFailure.timeout
            }
            XCTFail("a partial export was written")
        } catch {}

        XCTAssertFalse(files.fileExists(atPath: destination.path))
    }

    func testADiscardWhileASaveRunsSaysToWait() async {
        let fake = Fake([Self.transcript("a.txt")])
        fake.holdsExport = true
        let unsaved = await refreshed(fake)
        let saving = Task { await unsaved.save(Self.transcript("a.txt"), to: URL(filePath: "/Notes/a.txt")) }
        await waitUntil { fake.heldExport != nil }

        let discarded = await unsaved.discard(Self.transcript("a.txt"))

        XCTAssertFalse(discarded)
        XCTAssertEqual(unsaved.error, "Aria is still saving this transcript. Try again when it’s done.")
        let saved = await unsaved.save(Self.transcript("b.txt"), to: URL(filePath: "/Notes/b.txt"))
        XCTAssertFalse(saved)
        XCTAssertEqual(unsaved.error(on: Self.transcript("b.txt")), UnsavedTranscripts.busyNotice)
        XCTAssertNil(unsaved.error(on: Self.transcript("a.txt")), "it is about the other one")
        fake.heldExport?.resume()
        _ = await saving.value
    }

    func testAReadWhileAriaIsOffSaysSoAndKeepsTheList() async {
        let fake = Fake([Self.transcript("a.txt")])
        fake.readFailure = .unavailable
        let unsaved = await refreshed(fake)

        let text = await unsaved.text(of: Self.transcript("a.txt"))

        XCTAssertEqual(text, .unavailable)
        XCTAssertNil(unsaved.error)
        XCTAssertEqual(fake.lists, 1)
    }

    func testAListThePageCancelledLeavesNoFailure() async {
        let fake = Fake([Self.transcript("a.txt")])
        let unsaved = await refreshed(fake)
        fake.listFails = true

        let refresh = Task { await unsaved.refresh() }
        refresh.cancel()
        await refresh.value

        XCTAssertNil(unsaved.listFailure)
        XCTAssertEqual(unsaved.transcripts.map(\.name), ["a.txt"])
    }

    func testAReadOfAReplacedTranscriptRefreshesTheList() async {
        let fake = Fake([Self.transcript("a.txt")])
        fake.readFailure = .refused(.unsavedTranscriptMissing)
        let unsaved = await refreshed(fake)

        let text = await unsaved.text(of: Self.transcript("a.txt"))

        XCTAssertEqual(text, .unreadable)
        XCTAssertEqual(unsaved.error, UnsavedTranscripts.goneNotice)
        await waitUntil { fake.lists == 2 }
    }

    func testAListedTranscriptLivesInTheFolderAndNamesOnlyAFile() throws {
        let folder = URL(filePath: "/Users/me/.aria/unsaved", directoryHint: .isDirectory)
        var wire = Aria_Daemon_V1_UnsavedTranscript.with {
            $0.startedAt = .init(date: Date(timeIntervalSince1970: 100))
        }
        let unstarted = Aria_Daemon_V1_UnsavedTranscript.with { $0.name = "a.txt" }

        XCTAssertThrowsError(try UnsavedTranscript(unstarted, in: folder))
        wire.name = "a.txt"
        XCTAssertEqual(try UnsavedTranscript(wire, in: folder).path.path, "/Users/me/.aria/unsaved/a.txt")
        for refused in ["", ".", "..", "../a.txt", "a/b.txt"] {
            wire.name = refused
            XCTAssertThrowsError(try UnsavedTranscript(wire, in: folder), refused)
        }
    }

    func testAnInterruptedSessionFinishesByItselfOnceNothingRecords() async {
        let fake = Fake([])
        fake.sessions = [Self.session("a", .interrupted, hasFinishFailed: false)]
        let unsaved = await refreshed(fake)
        XCTAssertEqual(fake.finishes, [], "a session records")
        XCTAssertFalse(unsaved.sessions[0].isShown)

        fake.isRecording = false
        fake.listsUntilFinished = 3
        await unsaved.refresh()
        XCTAssertEqual(unsaved.sessions.map(\.state), [.finishing])

        for _ in 0..<200 where !unsaved.sessions.isEmpty { try? await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(unsaved.sessions, [])
        XCTAssertEqual(fake.finishes, ["a"])
    }

    func testAnInterruptedSessionThatFailedWaitsForThePerson() async {
        let fake = Fake([])
        fake.isRecording = false
        fake.sessions = [Self.session("a", .interrupted, hasFinishFailed: false)]
        fake.sessionFailures = ["a": .refused(.historyUnavailable)]
        let unsaved = await refreshed(fake)
        await unsaved.refresh()

        XCTAssertEqual(fake.finishes, ["a"], "one try")
        XCTAssertEqual(unsaved.sessions, [Self.session("a", .interrupted)])
        XCTAssertNil(unsaved.error, "nobody asked for it")

        fake.sessionFailures = [:]
        let isAccepted = await unsaved.finish(unsaved.sessions[0])
        XCTAssertTrue(isAccepted)
    }

    func testABusyDaemonGetsAnotherTry() async {
        let fake = Fake([])
        fake.isRecording = false
        fake.sessions = [Self.session("a", .interrupted, hasFinishFailed: false)]
        fake.sessionFailures = ["a": .refused(.busy)]
        let unsaved = await refreshed(fake)
        XCTAssertFalse(unsaved.sessions[0].isShown)

        fake.sessionFailures = [:]
        await unsaved.refresh()
        XCTAssertEqual(fake.finishes, ["a", "a"])
        XCTAssertTrue(unsaved.isFinishing)
    }

    func testStorageThatCanNotOpenKeepsAFinishingSessionAndTheListing() async {
        let fake = Fake([])
        fake.sessions = [Self.session("a", .finishing), Self.session("b", .missing)]
        let unsaved = await refreshed(fake)

        fake.isStorageOpen = false
        await unsaved.refresh()
        XCTAssertEqual(unsaved.sessions, fake.sessions)

        fake.sessions.removeFirst()
        fake.isStorageOpen = true
        for _ in 0..<200 where unsaved.isFinishing { try? await Task.sleep(for: .milliseconds(10)) }
        XCTAssertEqual(unsaved.sessions.map(\.id), ["b"])
    }

    func testARestoredOrDeletedSessionLeavesTheList() async {
        for change in [UnsavedTranscripts.restore, UnsavedTranscripts.retryFinalPass, UnsavedTranscripts.delete] {
            let fake = Fake([])
            fake.sessions = [Self.session("a", .missing), Self.session("b", .missing)]
            let unsaved = await refreshed(fake)

            let isChanged = await change(unsaved)(Self.session("a", .missing))

            XCTAssertTrue(isChanged)
            XCTAssertEqual(unsaved.sessions.map(\.id), ["b"])
            // A restored transcript can come back unsaved.
            await waitUntil { fake.lists == 2 }
        }
    }

    func testASessionChangeThatFailsSaysWhy() async {
        typealias Change = (UnsavedTranscripts) -> (SavedSession) async -> Bool
        let failures: [(Change, DaemonFailure, String)] = [
            (UnsavedTranscripts.finish, .refused(.busy), UnsavedTranscripts.busyNotice),
            (UnsavedTranscripts.finish, .refused(.unsavedTranscriptMissing), UnsavedTranscripts.sessionGoneNotice),
            (UnsavedTranscripts.finish, .unavailable, DaemonFailure.offlineMessage),
            (UnsavedTranscripts.finish, .other, "Aria couldn’t finish this transcription. Try again."),
            (
                UnsavedTranscripts.restore, .refused(.historyUnavailable),
                "Aria can’t restore this transcript until history opens. Try again later."
            ),
            (UnsavedTranscripts.restore, .timeout, "Aria couldn’t restore this transcript. Try again."),
            (
                UnsavedTranscripts.delete, .refused(.busy),
                "Aria is still writing this transcription. Try again when it’s done."
            ),
            (
                UnsavedTranscripts.delete, .refused(.historyUnavailable),
                "Aria can’t delete this transcription until history opens. Try again later."
            ),
        ]
        for (change, failure, message) in failures {
            let session = Self.session("a", .interrupted)
            let fake = Fake([])
            fake.sessions = [session]
            fake.sessionFailures = ["a": failure]
            let unsaved = await refreshed(fake)

            let isChanged = await change(unsaved)(session)

            XCTAssertFalse(isChanged, message)
            XCTAssertEqual(unsaved.error, message)
            XCTAssertEqual(unsaved.sessions, [session], message)
            XCTAssertFalse(unsaved.isChanging, message)
            guard failure == .refused(.unsavedTranscriptMissing) else { continue }
            await waitUntil { unsaved.sessions.isEmpty }
        }
    }

    func testRestoreAllKeepsOnlyTheSessionsItCouldNotRestore() async {
        let fake = Fake([])
        let interrupted = Self.session("d", .interrupted)
        fake.sessions = ["a", "b", "c"].map { Self.session($0, .missing) } + [interrupted]
        fake.sessionFailures = ["a": .other, "b": .refused(.unsavedTranscriptMissing)]
        let unsaved = await refreshed(fake)

        let isRestored = await unsaved.restoreAll()

        XCTAssertFalse(isRestored)
        XCTAssertEqual(unsaved.sessions.map(\.id), ["a", "d"])
        XCTAssertEqual(unsaved.error, "Aria couldn’t restore every transcript. Try again.")
    }

    func testASessionInAStateThisBuildDoesNotKnowIsLeftOut() throws {
        var wire = Aria_Daemon_V1_SavedSession.with {
            $0.id = "a"
            $0.startedAt = .init(date: Date(timeIntervalSince1970: 100))
            $0.state = .UNRECOGNIZED(9)
        }
        XCTAssertNil(try SavedSession(wire))

        wire.state = .interrupted
        XCTAssertNil(try XCTUnwrap(SavedSession(wire)).audioDeadline)
        wire.state = .passFailed
        XCTAssertEqual(try XCTUnwrap(SavedSession(wire)).state, .passFailed)
        wire.id = ""
        XCTAssertThrowsError(try SavedSession(wire))
    }

    func testARowSaysHowLongTheAudioItNeedsStays() {
        let deadline = Date(timeIntervalSince1970: 100_000)
        let day = deadline.formatted(.dateTime.month(.abbreviated).day())
        for state in [SavedSession.State.interrupted, .passFailed] {
            let session = Self.session("a", state, audioDeadline: deadline)
            XCTAssertTrue(session.rowDetail(now: .distantPast).hasSuffix("audio kept until \(day)"))
            XCTAssertTrue(session.rowDetail(now: deadline).hasSuffix("audio will be deleted soon"))
        }
        XCTAssertFalse(
            Self.session("a", .missing, audioDeadline: deadline).rowDetail(now: .distantPast).contains("audio"))
    }
}
