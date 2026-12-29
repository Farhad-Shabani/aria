import Combine
import XCTest

@testable import Aria

final class PaletteUnsavedTranscriptTests: XCTestCase {
    private static let liveFile = URL(filePath: "/transcripts/live.txt")

    private static func transcript(_ name: String) -> UnsavedTranscript {
        UnsavedTranscript(
            name: name, path: URL(filePath: "/transcripts/.unsaved/\(name)"),
            startedAt: Date(timeIntervalSince1970: 100), duration: 60)
    }

    private static func session(
        _ id: String, _ state: SavedSession.State, hasFinishFailed: Bool = true
    ) -> SavedSession {
        SavedSession(
            id: id, startedAt: Date(timeIntervalSince1970: 100), state: state, audioDeadline: nil,
            hasFinishFailed: hasFinishFailed)
    }

    private static func entry(_ id: UInt64, transcript: String? = nil) -> HistoryItem {
        var entry = HistoryItem(id: id, created: Date(timeIntervalSince1970: 200), text: "", status: .success)
        if let transcript { entry.kind = .systemTranscription(transcript: transcript, read: nil) }
        return entry
    }

    private func openModel(
        unsaved: [UnsavedTranscript], history: [HistoryItem]? = nil, opening shown: UnsavedTranscript? = nil
    ) -> PaletteModel {
        var model = PaletteModel()
        model.reset(prompts: [], isSystemTranscriptionRunning: false)
        if let history {
            model.keepsHistory = true
            model.replace(history: .init(query: "", section: nil, items: history))
        }
        model.replace(unsaved: unsaved)
        if let shown { model.show(.unsaved(shown)) }
        return model
    }

    func testUnsavedTranscriptsArePinnedFirstWithOrWithoutHistory() {
        let unsaved = [Self.transcript("a.txt"), Self.transcript("b.txt")]
        let withoutHistory = openModel(unsaved: unsaved)
        let withHistory = openModel(unsaved: unsaved, history: [Self.entry(1)])

        for model in [withoutHistory, withHistory] {
            XCTAssertEqual(model.items.prefix(2), [.unsaved(unsaved[0]), .unsaved(unsaved[1])])
            XCTAssertEqual(model.selected, .unsaved(unsaved[0]))
        }
        XCTAssertEqual(withoutHistory.items[2].command?.action, .startTranscription)
        XCTAssertEqual(withHistory.items.dropFirst(2).map(\.id), ["entry-1"])
    }

    func testARunningSessionsRowStaysAboveTheUnsavedOnes() {
        let unsaved = Self.transcript("a.txt")
        var withoutHistory = openModel(unsaved: [unsaved])
        var withHistory = openModel(unsaved: [unsaved], history: [Self.entry(1)])

        withoutHistory.replace(isSystemTranscriptionRunning: true)
        withHistory.replace(isSystemTranscriptionRunning: true)

        for var model in [withoutHistory, withHistory] {
            for query in ["", "transcript"] {
                model.query = query
                XCTAssertEqual(model.items.first?.command?.action, .showLiveTranscript)
                XCTAssertEqual(model.items[1], .unsaved(unsaved))
                XCTAssertEqual(model.items.filter { $0.command?.action == .showLiveTranscript }.count, 1)
            }
        }
    }

    func testASearchKeepsTheUnsavedRowsOnlyWhenItMatchesThem() {
        var model = openModel(unsaved: [Self.transcript("a.txt")])
        let session = Self.session("s", .interrupted)
        model.replace(sessions: [session])
        XCTAssertEqual(model.items.prefix(2), [.unsaved(Self.transcript("a.txt")), .session(session)])

        model.query = "couldn’t finish"
        XCTAssertEqual(model.items.first, .session(session))
        XCTAssertFalse(model.items.contains(.unsaved(Self.transcript("a.txt"))))

        model.query = "unsaved"
        XCTAssertEqual(model.items.first, .unsaved(Self.transcript("a.txt")))

        model.query = "/"
        XCTAssertEqual(model.selected?.command?.action, .startTranscription)
        XCTAssertFalse(model.items.contains(.unsaved(Self.transcript("a.txt"))))

        model.query = "settings"
        XCTAssertFalse(model.items.contains(.unsaved(Self.transcript("a.txt"))))
    }

    func testASearchFindsAnUnsavedTranscriptByItsWordsButNotWithAnOlderAnswer() {
        let found = Self.transcript("a.txt")
        var model = openModel(unsaved: [found, Self.transcript("b.txt")])
        model.query = " budget "
        model.replace(matches: .init(query: "budg", names: ["b.txt"]))
        XCTAssertFalse(model.items.contains { if case .unsaved = $0 { true } else { false } })

        model.replace(matches: .init(query: "budget", names: ["a.txt"]))
        XCTAssertEqual(model.items.first, .unsaved(found))

        model.query = "settings"
        XCTAssertEqual(model.selected, .command(.settings))
        model.replace(matches: .init(query: "settings", names: ["a.txt"]))
        XCTAssertEqual(model.selected, .command(.settings), "a late answer doesn't change what Return opens")
        XCTAssertGreaterThan(model.items.firstIndex(of: .unsaved(found)) ?? 0, 0)
        XCTAssertFalse(model.items.contains(.unsaved(Self.transcript("b.txt"))))
    }

    func testTheUnsavedPageOffersSaveAndDiscardWhateverHistoryKeeps() {
        let transcript = Self.transcript("a.txt")
        for keepsHistory in [false, true] {
            var model = openModel(unsaved: [transcript], opening: transcript)
            model.keepsHistory = keepsHistory

            let actions = PaletteActions(model: model).all
            let changing = PaletteActions(model: model, isChangingUnsaved: true).all

            XCTAssertEqual(actions.map(\.kind), [.saveTranscript(transcript), .discardTranscript(transcript)])
            XCTAssertTrue(actions.allSatisfy { $0.isInFooter && $0.isEnabled })
            XCTAssertEqual(actions.map(\.title), ["Save…", "Discard…"])
            XCTAssertEqual(actions.first?.key.label, "⌘S")
            XCTAssertEqual(changing.map(\.isEnabled), [false, false])
        }
    }

    func testEscapeOrTheShortcutOnTheUnsavedPageAsksBeforeLeaving() {
        let transcript = Self.transcript("a.txt")
        var model = openModel(unsaved: [transcript], opening: transcript)

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.transcriptConfirmation, .previousSearch)
        model.transcriptConfirmation = nil
        XCTAssertFalse(model.requestClose())
        XCTAssertEqual(model.transcriptConfirmation, .previousSearch)
        model.transcriptConfirmation = nil
        model.returnToSearch()

        XCTAssertEqual(model.transcriptConfirmation, .mainSearch)
        XCTAssertEqual(model.page, .unsaved(transcript))
    }

    @MainActor
    func testCommandEscapeClearsTheSearchOnlyWhenTheTranscriptIsRemoved() async throws {
        let transcript = Self.transcript("a.txt")
        let folder = transcript.path.deletingLastPathComponent()
        let copy = URL(filePath: "/Notes/a.txt")
        var fails = true
        var exported: URL?
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    .init(transcripts: [transcript], isHistoryFull: false, unsavedDir: folder, sessions: [])
                },
                discard: { _, _ in if fails { throw DaemonFailure.unavailable } },
                read: { _ in
                    XCTFail("Unexpected read")
                    return .unreadable
                },
                export: { _, file, _ in
                    exported = file
                    return Data()
                }, finish: { _ in }, restore: { _ in },
                finalPass: { _ in .done }, retryFinalPass: { _ in }, delete: { _ in }))
        let controller = PaletteController.stub(unsaved: unsaved)
        let home = Self.key("\u{1B}", .command, code: 53)
        func confirm(_ action: PaletteController.TranscriptAction) throws {
            let destination = try XCTUnwrap(controller.model.transcriptConfirmation)
            controller.model.transcriptConfirmation = nil
            controller.finishTranscript(action, returningTo: destination)
        }

        await unsaved.refresh()
        controller.model.query = "unsaved"
        controller.choose(.unsaved(transcript))
        XCTAssertTrue(controller.press(home))
        controller.model.transcriptConfirmation = nil
        XCTAssertEqual(controller.model.page, .unsaved(transcript))
        XCTAssertEqual(controller.model.query, "unsaved")

        XCTAssertTrue(controller.press(home))
        try confirm(.discard)
        try await waitForViews { unsaved.error != nil }
        XCTAssertEqual(controller.model.page, .unsaved(transcript))
        XCTAssertEqual(controller.model.query, "unsaved")

        fails = false
        controller.escape()
        try confirm(.discard)
        try await waitForViews { controller.model.page == .commands }
        XCTAssertEqual(controller.model.query, "unsaved")

        for action in [PaletteController.TranscriptAction.discard, .save(copy)] {
            await unsaved.refresh()
            controller.model.query = "unsaved"
            controller.choose(.unsaved(transcript))
            XCTAssertTrue(controller.press(home))
            try confirm(action)
            try await waitForViews { controller.model.page == .commands }
            XCTAssertEqual(controller.model.query, "")
        }
        XCTAssertEqual(exported, copy)
    }

    @MainActor
    func testSavingATextAriaStillImprovesAsksOnceAndWaitsInTheList() async throws {
        var transcript = Self.transcript("a.txt")
        transcript.sessionID = "a"
        let listed = [transcript]
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    .init(
                        transcripts: listed, isHistoryFull: false, unsavedDir: URL(filePath: "/transcripts/.unsaved"),
                        sessions: [])
                },
                discard: { _, _ in XCTFail("it isn't ready") }, read: { _ in .unreadable },
                export: { _, _, _ in
                    XCTFail("it isn't ready")
                    return Data()
                }, finish: { _ in }, restore: { _ in }, finalPass: { _ in .waiting }, retryFinalPass: { _ in },
                delete: { _ in }))
        let controller = PaletteController.stub(unsaved: unsaved)
        await unsaved.refresh()
        controller.choose(.unsaved(transcript))
        XCTAssertTrue(controller.press(Self.key("s", .command)))
        try await waitForViews { controller.model.earlySave == .previousSearch }

        controller.finishTranscript(.saveWhenReady(URL(filePath: "/Notes/a.txt")), returningTo: .previousSearch)
        XCTAssertEqual(controller.model.page, .commands)
        XCTAssertNil(controller.model.earlySave)
        await unsaved.refresh()
        XCTAssertEqual(unsaved.waitingSaves.keys.map(\.self), ["a.txt"])
        XCTAssertTrue(controller.model.items.contains(.unsaved(transcript)))
    }

    @MainActor
    func testAWaitingSaveSurvivesAnotherSaveFailingDuringItsFinalPassCheck() async {
        var call = Self.transcript("a.txt")
        call.sessionID = "a"
        let other = Self.transcript("b.txt")
        let destination = URL(filePath: "/Notes/a.txt")
        let firstList = Gate()
        let checking = Gate()
        let writing = Gate()
        let saved = XCTestExpectation(description: "The waiting copy was saved")
        var lists = 0
        var checks = 0
        var copies: [URL] = []
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    lists += 1
                    if lists == 1 { await firstList.wait() }
                    return .init(
                        transcripts: [call, other], isHistoryFull: false,
                        unsavedDir: call.path.deletingLastPathComponent(), sessions: [])
                },
                discard: { transcript, _ in
                    XCTAssertEqual(transcript, call)
                    saved.fulfill()
                }, read: { _ in .unreadable },
                export: { transcript, file, replacing in
                    if transcript == other {
                        await writing.wait()
                        throw DaemonFailure.unavailable
                    }
                    XCTAssertEqual(transcript, call)
                    XCTAssertEqual(replacing, .only(nil))
                    copies.append(file)
                    return Data()
                }, finish: { _ in }, restore: { _ in },
                finalPass: { _ in
                    checks += 1
                    if checks == 1 { await checking.wait() }
                    return .done
                }, retryFinalPass: { _ in }, delete: { _ in }))

        unsaved.saveWhenReady(call, to: destination)
        await firstList.reached()
        let refresh = Task { await unsaved.refresh() }
        await checking.reached()
        firstList.open()
        let saving = Task { await unsaved.save(other, to: URL(filePath: "/Notes/b.txt")) }
        await writing.reached()
        checking.open()
        await refresh.value
        XCTAssertEqual(unsaved.waitingSaves[call.name]?.destination, destination)
        XCTAssertTrue(copies.isEmpty)

        writing.open()
        let succeeded = await saving.value
        XCTAssertFalse(succeeded)
        let result = await XCTWaiter.fulfillment(of: [saved], timeout: 2)
        XCTAssertEqual(result, .completed)
        XCTAssertEqual(copies, [destination])
        XCTAssertTrue(unsaved.waitingSaves.isEmpty)
        XCTAssertEqual(unsaved.error, DaemonFailure.offlineMessage)
        XCTAssertEqual(lists, 2)
    }

    @MainActor
    func testAQueuedSaveKeepsItsDestinationWhileItsSessionFinishesDuringAnotherCopy() async {
        var first = Self.transcript("a.txt")
        first.sessionID = "a"
        var next = Self.transcript("b.txt")
        next.sessionID = "b"
        let destination = URL(filePath: "/Notes/second.txt")
        let writing = Gate()
        let listing = Gate()
        let saved = XCTestExpectation(description: "The second copy was saved")
        var list = UnsavedTranscriptList(
            transcripts: [first, next], isHistoryFull: false, unsavedDir: first.path.deletingLastPathComponent(),
            sessions: [])
        var lists = 0
        var copies: [URL] = []
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    lists += 1
                    if lists == 2 { await listing.wait() }
                    return list
                },
                discard: { transcript, _ in
                    if transcript == next { saved.fulfill() }
                }, read: { _ in .unreadable },
                export: { transcript, file, _ in
                    if transcript == first { await writing.wait() }
                    copies.append(file)
                    return Data()
                }, finish: { _ in }, restore: { _ in }, finalPass: { _ in .done }, retryFinalPass: { _ in },
                delete: { _ in }))

        let firstDestination = URL(filePath: "/Notes/first.txt")
        unsaved.saveWhenReady(first, to: firstDestination)
        await writing.reached()
        unsaved.saveWhenReady(next, to: destination)
        await listing.reached()
        list.transcripts = [first]
        list.sessions = [Self.session("b", .finishing)]
        await unsaved.refresh()
        listing.open()
        XCTAssertEqual(unsaved.waitingSaves[next.name]?.destination, destination)

        list.transcripts = [first, next]
        list.sessions = []
        await unsaved.refresh()
        writing.open()
        let result = await XCTWaiter.fulfillment(of: [saved], timeout: 2)
        XCTAssertEqual(result, .completed)
        XCTAssertEqual(copies, [firstDestination, destination])
        XCTAssertTrue(unsaved.waitingSaves.isEmpty)
    }

    @MainActor
    func testRefreshesDuringLookupsCheckBothSavesBeforeRecheckingOnlyThePendingOne() async {
        let calls = ["a", "b"].map { id in
            var call = Self.transcript("\(id).txt")
            call.sessionID = id
            return call
        }
        let listings = [Gate(), Gate()]
        let pending = Gate()
        let ready = Gate()
        var lists = 0
        var checks: [String] = []
        var copies: [String: URL] = [:]
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    lists += 1
                    if lists <= listings.count { await listings[lists - 1].wait() }
                    return .init(
                        transcripts: calls, isHistoryFull: false, unsavedDir: calls[0].path.deletingLastPathComponent(),
                        sessions: [])
                },
                discard: { _, _ in }, read: { _ in .unreadable },
                export: { transcript, file, _ in
                    copies[transcript.name] = file
                    return Data()
                }, finish: { _ in }, restore: { _ in },
                finalPass: { id in
                    checks.append(id)
                    if checks.count == 1 {
                        await pending.wait()
                        return .waiting
                    }
                    if checks.count == 2 { await ready.wait() }
                    return .done
                }, retryFinalPass: { _ in }, delete: { _ in }))

        for (call, listing) in zip(calls, listings) {
            unsaved.saveWhenReady(call, to: URL(filePath: "/Notes/\(call.name)"))
            await listing.reached()
        }
        let refresh = Task { await unsaved.refresh() }
        await pending.reached()
        for listing in listings { listing.open() }
        await unsaved.refresh()
        pending.open()
        await ready.reached()
        await unsaved.refresh()
        ready.open()
        await refresh.value

        XCTAssertEqual(Set(checks.prefix(2)), ["a", "b"])
        XCTAssertEqual(checks.count, 3)
        XCTAssertEqual(copies, ["a.txt": URL(filePath: "/Notes/a.txt"), "b.txt": URL(filePath: "/Notes/b.txt")])
    }

    @MainActor
    func testARefreshDuringAFinalPassCheckSavesTheNewlyReadyTranscript() async {
        var call = Self.transcript("a.txt")
        call.sessionID = "a"
        let destination = URL(filePath: "/Notes/a.txt")
        let checking = Gate()
        let saved = XCTestExpectation(description: "The final text was saved")
        var checks = 0
        var copies: [URL] = []
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in
                    .init(
                        transcripts: [call], isHistoryFull: false, unsavedDir: call.path.deletingLastPathComponent(),
                        sessions: [])
                },
                discard: { _, _ in saved.fulfill() }, read: { _ in .unreadable },
                export: { _, file, _ in
                    copies.append(file)
                    return Data()
                }, finish: { _ in }, restore: { _ in },
                finalPass: { _ in
                    checks += 1
                    if checks == 1 {
                        await checking.wait()
                        return .waiting
                    }
                    return .done
                }, retryFinalPass: { _ in }, delete: { _ in }))

        unsaved.saveWhenReady(call, to: destination)
        await checking.reached()
        await unsaved.refresh()
        checking.open()

        let result = await XCTWaiter.fulfillment(of: [saved], timeout: 2)
        XCTAssertEqual(result, .completed)
        XCTAssertEqual(copies, [destination])
        XCTAssertTrue(unsaved.waitingSaves.isEmpty)
    }

    func testAPageWhoseTranscriptLeftTheListGoesBackToTheCommands() {
        let kept = Self.transcript("b.txt")
        var model = openModel(unsaved: [Self.transcript("a.txt"), kept])
        model.show(.unsaved(Self.transcript("a.txt")))

        model.replace(unsaved: [kept])

        XCTAssertEqual(model.page, .commands)
        XCTAssertEqual(model.items.first, .unsaved(kept))
    }

    @MainActor
    func testTheRunningCallsRowsShowItLargeInTheCallPanel() {
        let app = AppDelegate(callEffects: .init(announce: { _ in }))
        app.systemTranscriptionStatus.handle(
            .with {
                $0.stage = .started
                $0.transcriptPath = Self.liveFile.path(percentEncoded: false)
            })
        let entry = Self.entry(1, transcript: Self.liveFile.path(percentEncoded: false))
        for row in [PaletteItem.command(.liveTranscript()), .entry(entry)] {
            for returnsFocus in [false, true] {
                let returned = PassthroughSubject<Void, Never>()
                app.palette.focusReturn = { _ in returnsFocus ? returned.eraseToAnyPublisher() : nil }
                app.palette.choose(row)
                if returnsFocus {
                    XCTAssertNil(app.callPresenter.pageSize)
                    returned.send()
                }
                XCTAssertEqual(app.callPresenter.pageSize, .large)
                XCTAssertEqual(app.palette.model.page, .commands)
                app.callPresenter.collapse()
            }
        }
    }

    func testOnlyTheRunningSessionsEntryIsLiveAndReadsAsTranscribing() {
        var model = openModel(unsaved: [])
        model.transcriptFile = Self.liveFile
        let live = Self.entry(1, transcript: Self.liveFile.path(percentEncoded: false))
        var named = live
        named.title = "Standup"
        let other = Self.entry(2, transcript: "/transcripts/old.txt")
        XCTAssertFalse(model.isLive(live), "No session runs")

        model.replace(isSystemTranscriptionRunning: true)

        XCTAssertTrue(model.isLive(live))
        XCTAssertFalse(model.isLive(other))
        XCTAssertFalse(model.isLive(Self.entry(3)))
        XCTAssertEqual(model.liveName(of: live), "Transcribing…")
        XCTAssertNil(model.liveName(of: named))
        XCTAssertNil(model.liveName(of: other))
    }

    func testShowInFinderIsOfferedOnlyForMacAudioEntries() {
        let transcriptPath = "/transcripts/standup.txt"
        let macAudio = Self.entry(1, transcript: transcriptPath)
        var dictation = Self.entry(2)
        dictation.text = "Hello"
        var model = openModel(unsaved: [], history: [macAudio, dictation])
        model.open(entry: macAudio.id)

        let onPage = PaletteActions(model: model, detail: macAudio).all.map(\.kind)
        let onDictation = PaletteActions(model: model, detail: dictation).all.map(\.kind)

        XCTAssertTrue(onPage.contains(.showInFinder(URL(filePath: transcriptPath))))
        XCTAssertFalse(onDictation.contains { if case .showInFinder = $0 { true } else { false } })
    }

    func testACallWhoseFileIsMissingHasOneRowAndKeepsItsPage() {
        var entry = Self.entry(7, transcript: "/transcripts/call.txt")
        entry.title = "Release plan"
        entry.text = "Morning."
        var missing = Self.session("call", .missing)
        missing.entryID = 7
        var model = openModel(unsaved: [], history: [Self.entry(8), entry])
        model.replace(sessions: [missing])

        XCTAssertEqual(model.items.map(\.id), ["session-call", "entry-8"])
        XCTAssertEqual(model.items.first?.spokenTitle.hasPrefix("Release plan, Missing Transcript · "), true)
        let onRow = PaletteActions(model: model)
        XCTAssertEqual(onRow.returnTitle(typingInto: "Notes"), "Restore")
        XCTAssertEqual(onRow.all.map(\.title), ["Delete…", "Open"])
        XCTAssertTrue(onRow.all.contains { $0.kind == .openEntry(7) })

        model.query = "missing"
        XCTAssertTrue(model.items.contains { $0.id == "session-call" })
        model.query = "budget"
        model.replace(history: .init(query: "budget", section: nil, items: [entry]))
        XCTAssertEqual(model.items.map(\.id).filter { $0.hasSuffix("-call") || $0 == "entry-7" }, ["entry-7"])

        model.open(entry: 7)
        entry.kind = .systemTranscription(transcript: "/transcripts/call.txt", read: .unavailable)
        let onPage = PaletteActions(model: model, detail: entry, tabs: TranscriptTabs()).all
        XCTAssertEqual(onPage.map(\.title), ["Copy", "Restore", "Rename", "Delete…"])
        XCTAssertTrue(onPage.contains { $0.kind == .restoreSession(missing) })

        model.replace(sessions: [])
        XCTAssertEqual(
            PaletteActions(model: model, detail: entry, tabs: TranscriptTabs()).all.map(\.title),
            ["Copy", "Rename", "Delete…"], "no prompt can run on a file that is gone")
    }

    func testOneRowStandsForAnEntryOnlyWithoutItsWholeTranscript() {
        let entry = Self.entry(7, transcript: "/transcripts/call.txt")
        for (state, rows) in [
            (SavedSession.State.interrupted, ["session-call"]), (.missing, ["session-call"]),
            (.passFailed, ["session-call", "entry-7"]), (.finishing, ["session-call", "entry-7"]),
        ] {
            var session = Self.session("call", state)
            session.entryID = 7
            var model = openModel(unsaved: [], history: [entry])
            model.replace(sessions: [session])
            XCTAssertEqual(model.items.map(\.id), rows)
            XCTAssertEqual(
                PaletteActions(model: model).all.contains { $0.kind == .openEntry(7) }, rows.count == 1)
        }
    }

    func testAFailedSessionsRowOffersToGoOnAndDeleteAndAnUntriedOneHasNoRow() {
        let expected: [(SavedSession, String?, [PaletteAction.Kind])] = [
            (Self.session("i", .interrupted), "Try Again", [.deleteSession(Self.session("i", .interrupted))]),
            (Self.session("p", .passFailed), "Try Again", [.deleteSession(Self.session("p", .passFailed))]),
            (Self.session("m", .missing), "Restore", [.deleteSession(Self.session("m", .missing))]),
            (Self.session("f", .finishing), nil, []),
        ]
        for (session, title, kinds) in expected {
            var model = openModel(unsaved: [])
            model.replace(sessions: [session])
            XCTAssertEqual(model.selected, .session(session))
            let actions = PaletteActions(model: model)
            XCTAssertEqual(actions.returnTitle(typingInto: nil), title)
            XCTAssertEqual(actions.all.map(\.kind), kinds)
        }

        var model = openModel(unsaved: [])
        model.replace(sessions: [Self.session("i", .interrupted, hasFinishFailed: false)])
        XCTAssertFalse(model.items.contains { if case .session = $0 { true } else { false } })
    }

    @MainActor
    func testChangingTheSearchOrClosingTheMissingListClearsASessionError() async {
        let missing = ["a", "b", "c", "d"].map { Self.session($0, .missing) }
        let unsaved = UnsavedTranscripts(
            effects: .init(
                list: { _, _ in throw DaemonFailure.unavailable }, discard: { _, _ in }, read: { _ in .unreadable },
                export: { _, _, _ in Data() }, finish: { _ in }, restore: { _ in throw DaemonFailure.unavailable },
                finalPass: { _ in .done }, retryFinalPass: { _ in }, delete: { _ in }))
        let controller = PaletteController.stub(unsaved: unsaved)
        controller.model.replace(sessions: missing)
        controller.model.listMissingTranscripts()

        await unsaved.restore(missing[0])
        XCTAssertEqual(unsaved.error, DaemonFailure.offlineMessage)
        controller.model.query = "missing"
        XCTAssertNil(unsaved.error)

        controller.model.query = ""
        await unsaved.restore(missing[0])
        XCTAssertNotNil(unsaved.error)
        controller.escape()
        XCTAssertNil(controller.model.listing)
        XCTAssertNil(unsaved.error)
    }

    func testMoreThanThreeMissingTranscriptsShareOneRowThatListsThem() {
        let missing = ["a", "b", "c", "d"].map { Self.session($0, .missing) }
        let interrupted = Self.session("i", .interrupted)
        var model = openModel(unsaved: [])
        model.replace(sessions: Array(missing.prefix(3)))
        XCTAssertEqual(model.items.prefix(3), missing.prefix(3).map(PaletteItem.session)[...])

        model.replace(sessions: missing + [interrupted])
        XCTAssertEqual(model.items.prefix(2), [.session(interrupted), .missingTranscripts(count: 4)])
        XCTAssertFalse(model.items.contains(.session(missing[0])))
        XCTAssertEqual(PaletteItem.missingTranscripts(count: 4).spokenTitle, "4 Missing Transcripts")

        model.listMissingTranscripts()
        XCTAssertEqual(model.items, missing.map(PaletteItem.session))
        XCTAssertEqual(
            PaletteActions(model: model).all.map(\.kind), [.deleteSession(missing[0]), .restoreAllSessions])

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.selected, .missingTranscripts(count: 4))

        for goBack in [
            { _ = $0.escape() }, { $0.replace(sessions: Array(missing.prefix(3))) },
        ] as [(inout PaletteModel) -> Void] {
            var model = openModel(unsaved: [])
            model.replace(sessions: missing)
            model.query = "missing"
            model.listMissingTranscripts()
            XCTAssertEqual(model.query, "")
            goBack(&model)
            XCTAssertNil(model.listing)
            XCTAssertEqual(model.query, "missing", "what was typed comes back")
        }
    }
}
