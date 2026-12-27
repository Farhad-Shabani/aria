import XCTest

@testable import Aria

@MainActor
final class PaletteTranscriptTests: XCTestCase {
    private static let chat = ChatKey(assistantID: .claudeCode, name: "signing-key")
    private static let nextTab = key("\t", .control)
    private static let previousTab = key("\u{19}", [.control, .shift])

    @MainActor
    private final class Daemon {
        struct Start: Equatable {
            let question: String
            let context: ChatContext?
        }

        var started: [Start] = []
        var asked: [String: ChatKey] = [:]
        var linked: ChatKey?
        var text = "Morning."
        var isGone = false
        /// `nil` once the chat was deleted.
        var saved: [HistoryItem]? = []
        var results = [note]
        var title: String?
        private(set) var renames: [String?] = []
        /// The name history has for the chat.
        var chatName = chat
        var finalPass = SessionTranscript.FinalPass.done
        var read: HistoryItem.TranscriptRead = .whole
        var refusal: DaemonFailure?

        var transcript: SessionTranscript {
            SessionTranscript(startedAt: .now, duration: 60, lines: [], speakers: [], finalPass: finalPass)
        }

        var history: HistoryState.Effects {
            .init(
                list: { _, _, _ in HistoryPage(items: [entry()]) },
                get: { _ in
                    if self.isGone { throw HistoryFailure.missing }
                    var entry = entry(text: self.text, linkedTo: self.linked)
                    entry.kind = .systemTranscription(transcript: "/transcripts/call.txt", read: self.read)
                    entry.title = self.title
                    entry.application = "Google Meet"
                    return entry
                },
                thread: { _ in self.results },
                rename: { _, title in
                    self.renames.append(title)
                    return entry()
                }, renameChat: { chat, _ in chat },
                delete: { _ in }, deleteChat: { _ in },
                clear: { HistoryClearResult(deletedEntries: 0, isCleanupPending: false) },
                regenerate: { _ in entry() }, copy: { _ in true })
        }

        var chats: Chats.Effects {
            .init(
                resolve: { ChatTarget(workdir: "/code/aria", assistantID: .claudeCode) },
                start: { question, context, _, _, _ in
                    self.started.append(Start(question: question, context: context))
                    if let refusal = self.refusal { throw refusal }
                    return StartedChat(ticket: 1, chat: chat)
                },
                ask: { question, chat, _, _, _ in
                    self.asked[question] = chat
                    return 2
                },
                cancel: { _ in },
                read: { key, _ in
                    guard let saved = self.saved, key == self.chatName else { throw HistoryFailure.missing }
                    return ChatPage(asks: saved, older: nil)
                },
                chat: { _ in
                    if self.saved == nil { throw HistoryFailure.missing }
                    return self.chatName
                }, pending: { _ in [] })
        }
    }

    nonisolated private static let note = PromptResult(
        id: 7, created: Date(timeIntervalSince1970: 0), promptName: "Note",
        text: "Ship on Monday:\n\n```\njust ship\n```")

    nonisolated private static func entry(
        text: String = "Morning.", linkedTo chat: ChatKey? = nil
    ) -> HistoryItem {
        var entry = HistoryItem(id: 42, created: Date(timeIntervalSince1970: 0), text: text, status: .success)
        entry.kind = .systemTranscription(transcript: "/transcripts/call.txt", read: .whole)
        entry.sessionID = "call"
        entry.transcriptChat = chat
        return entry
    }

    private func openTranscript(_ daemon: Daemon, linkedTo chat: ChatKey? = nil) async -> (
        PaletteController, TranscriptChats
    ) {
        let links = TranscriptChats()
        daemon.linked = chat
        let controller = PaletteController.stub(
            history: HistoryState(effects: daemon.history), chats: Chats(effects: daemon.chats),
            transcriptChats: links, reader: .stub { _ in daemon.transcript })
        controller.choose(.entry(Self.entry()))
        await eventually {
            controller.tabs?.hasChat == (chat != nil) && controller.model.transcript?.isLoading == false
        }
        return (controller, links)
    }

    func testControlTabStepsThroughATranscriptsTabsAndItsChat() async {
        let (controller, _) = await openTranscript(Daemon(), linkedTo: Self.chat)
        XCTAssertEqual(controller.tabs?.items.map(\.title), ["Note", "Transcript", "Chat"])
        XCTAssertEqual(controller.tabs?.current, .result(7))
        let copies = [PaletteAction.Kind.copyText(Self.note.text), .copyCode("just ship")]
        XCTAssertEqual(controller.actions.prefix(2).map(\.kind), copies)

        XCTAssertTrue(controller.press(Self.nextTab))
        XCTAssertEqual(controller.tabs?.current, .transcript)
        XCTAssertEqual(controller.actions.first?.kind, .copyDetail)
        XCTAssertFalse(controller.actions.contains { $0.kind == copies[1] }, "the transcript has no code")

        controller.model.followUp = "What is"
        XCTAssertTrue(controller.press(Self.nextTab))
        XCTAssertEqual(controller.model.page, .chat)
        XCTAssertEqual(controller.tabs?.current, .chat)
        XCTAssertEqual(controller.model.followUp, "What is", "a typed question goes along")

        XCTAssertTrue(controller.press(Self.previousTab))
        XCTAssertEqual(controller.model.page, .entry)
        XCTAssertEqual(controller.tabs?.current, .transcript)
        XCTAssertEqual(controller.model.followUp, "What is")
    }

    func testEscapeLeavesTheCallFromItsChat() async {
        let (controller, _) = await openTranscript(Daemon(), linkedTo: Self.chat)
        controller.choose(.chat)
        controller.escape()
        XCTAssertEqual(controller.model.page, .commands)
        XCTAssertNil(controller.tabs)
    }

    func testAQuestionGoesToTheChatAboutTheTranscript() async {
        let daemon = Daemon()
        let (controller, _) = await openTranscript(daemon, linkedTo: Self.chat)
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()

        XCTAssertEqual(controller.model.page, .chat)
        XCTAssertEqual(controller.model.followUp, "")
        await eventually { !daemon.asked.isEmpty }
        XCTAssertEqual(daemon.asked, ["Who has the key?": Self.chat])
        XCTAssertEqual(daemon.started, [])
    }

    func testTheFirstQuestionQuotesTheTranscriptAndItsChatStaysWithIt() async {
        let daemon = Daemon()
        let (controller, links) = await openTranscript(daemon)
        XCTAssertEqual(controller.tabs?.hasChat, false)
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await eventually { links.chat(on: 42) != nil }

        XCTAssertEqual(
            daemon.started, [.init(question: "Who has the key?", context: .quote(text: "Morning.", entry: 42))])
        XCTAssertEqual(links.chat(on: 42), Self.chat)
        XCTAssertEqual(controller.model.page, .chat)
        XCTAssertEqual(controller.tabs?.current, .chat)
        XCTAssertEqual(controller.model.followUp, "")
    }

    func testAChatNeverQuotesWordsDeletedWhileTheTranscriptIsOpen() async {
        let daemon = Daemon()
        let (controller, _) = await openTranscript(daemon)
        for (changed, text) in [("call", "Good."), (nil, "Bye.")] {
            daemon.text = text
            controller.transcriptChanged(of: "other")
            try? await Task.sleep(for: .milliseconds(20))
            XCTAssertNotEqual(controller.history.detail?.text, text)
            controller.transcriptChanged(of: changed)
            await settled { controller.history.detail?.text == text }
            XCTAssertEqual(controller.history.detail?.text, text, "a new stream names no session")
        }
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await settled { !daemon.started.isEmpty }
        XCTAssertEqual(daemon.started.map(\.context), [.quote(text: "Bye.", entry: 42)])
    }

    func testARefusedQuoteSaysSoAndKeepsTheQuestion() async {
        let daemon = Daemon()
        daemon.refusal = .refused(.historyMissing)
        let (controller, _) = await openTranscript(daemon)
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await settled { controller.chats.shown?.isReplying == false }

        XCTAssertEqual(controller.model.page, .chat)
        XCTAssertEqual(
            controller.chats.shown?.asks.last?.state, .failed(ChatAsk.quoteGone))
        controller.choose(.transcript)
        XCTAssertEqual(controller.model.followUp, "Who has the key?")
    }

    func testAChatWhoseQuoteWasDeletedOnItsWayGivesWayToANewOne() async {
        let daemon = Daemon()
        let (controller, links) = await openTranscript(daemon)
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await settled { links.chat(on: 42) != nil }
        controller.chats.apply(
            .with {
                $0.ticket = 1
                $0.stage = .failed
                $0.errorCode = .historyMissing
            })

        XCTAssertEqual(controller.chats.shown?.asks.last?.state, .failed(ChatAsk.quoteGone))
        XCTAssertFalse(controller.chats.takesFollowUp)
        controller.choose(.transcript)
        XCTAssertEqual(controller.model.followUp, "Who has the key?")
        controller.returnOnFollowUp()
        await settled { daemon.started.count == 2 }
        XCTAssertEqual(daemon.started.count, 2, "it asks with the text that is left")
    }

    func testARefusedQuoteNeverPutsTheQuestionInAnotherChat() async {
        let (controller, links) = await openTranscript(Daemon())
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await eventually { links.chat(on: 42) == Self.chat }

        controller.escape()
        let other = ChatKey(assistantID: .claudeCode, name: "release")
        controller.chats.open(other, folder: nil)
        controller.model.openChat()
        controller.chats.apply(
            .with {
                $0.ticket = 1
                $0.stage = .failed
                $0.errorCode = .historyMissing
            })

        XCTAssertNil(links.chat(on: 42))
        XCTAssertEqual(controller.chats.shown?.key, other)
        XCTAssertEqual(controller.model.followUp, "")
    }

    private func openSavedChat(_ daemon: Daemon) async -> (PaletteController, TranscriptChats) {
        var ask = HistoryItem(
            id: 50, kind: .ask(reply: "Ana has it."), created: Date(timeIntervalSince1970: 0), text: "Who has it?",
            status: .success)
        ask.chat = Self.chat
        daemon.saved = [ask]
        let (controller, links) = await openTranscript(daemon, linkedTo: Self.chat)
        controller.chats.keepsHistory = true
        controller.choose(.chat)
        await settled { controller.chats.shown?.asks.isEmpty == false && controller.history.detail != nil }
        XCTAssertEqual(controller.model.page, .chat)
        return (controller, links)
    }

    func testATranscriptDeletedElsewhereClosesItsChat() async {
        let daemon = Daemon()
        let (controller, links) = await openSavedChat(daemon)
        controller.transcriptChanged(of: "call")
        try? await Task.sleep(for: .milliseconds(20))
        XCTAssertEqual(controller.model.page, .chat)

        daemon.isGone = true
        controller.transcriptChanged(of: "call")
        await settled { controller.model.page == .commands }
        XCTAssertEqual(controller.model.page, .commands)
        XCTAssertNil(controller.chats.shown)
        XCTAssertNil(links.chat(on: 42))
    }

    func testAChatDeletedElsewhereClosesAndLeavesItsTranscript() async {
        let daemon = Daemon()
        let (controller, links) = await openSavedChat(daemon)
        (daemon.saved, daemon.linked) = (nil, nil)
        controller.transcriptChanged(of: nil)
        await settled { controller.model.page == .commands }
        XCTAssertEqual(controller.model.page, .commands)
        XCTAssertNil(controller.chats.shown)

        controller.choose(.entry(Self.entry()))
        await settled { controller.tabs?.items.count == 2 }
        XCTAssertEqual(controller.tabs?.items.map(\.title), ["Note", "Transcript"])
        XCTAssertNil(links.chat(on: 42))
    }

    func testAChatRenamedElsewhereStaysOpenWithTheTypedQuestion() async {
        let daemon = Daemon()
        let (controller, links) = await openSavedChat(daemon)
        controller.model.followUp = "What is"
        let renamed = ChatKey(assistantID: .claudeCode, name: "release")
        (daemon.chatName, daemon.linked) = (renamed, renamed)
        controller.transcriptChanged(of: "call")
        await settled { controller.chats.shown?.key == renamed && links.chat(on: 42) == renamed }

        XCTAssertEqual(controller.model.page, .chat)
        XCTAssertEqual(controller.chats.shown?.key, renamed)
        XCTAssertEqual(controller.tabs?.current, .chat)
        XCTAssertEqual(controller.model.followUp, "What is")

        daemon.saved = nil
        controller.transcriptChanged(of: "call")
        await settled { controller.model.page == .commands }
        XCTAssertEqual(controller.model.query, "What is", "a deleted chat gives the question back")
    }

    func testTheLivePageStaysUntilWordsWereTakenAway() async throws {
        let ended = EndedSessionTests.Daemon()
        let after = EndedSessions(effects: ended.effects)
        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.entryID = 42
            })
        let controller = PaletteController.stub(
            history: HistoryState(effects: Daemon().history), endedSessions: after)
        controller.model.show(.liveTranscript)
        func change(_ session: String?) async {
            controller.transcriptChanged(of: session)
            try? await Task.sleep(for: .milliseconds(20))
        }
        await change(nil)
        XCTAssertEqual(controller.model.page, .liveTranscript, "any other call can have changed")
        ended.finishText()
        await change("call")
        XCTAssertEqual(controller.model.page, .liveTranscript, "the final text took nothing away")
        after.transcriptChanged(of: "call")
        await settled { after.last?.stage == .ready }
        ended.title = "Release plan"
        await change("call")
        XCTAssertEqual(controller.model.page, .liveTranscript)

        ended.text = "Good."
        await change("call")
        XCTAssertEqual(controller.model.page, .entry)
    }

    func testADeletionReadBeforeItsEventClosesTheLivePage() async {
        let daemon = EndedSessionTests.Daemon()
        daemon.finishText()
        let gate = Gate()
        var effects = daemon.effects
        let read = effects.entry
        effects.entry = {
            await gate.wait()
            return try await read($0)
        }
        let after = EndedSessions(effects: effects)
        let controller = PaletteController.stub(
            history: HistoryState(effects: Daemon().history), endedSessions: after)
        func tell(_ stage: Aria_Daemon_V1_SystemTranscriptionStage, text: String = "") {
            let event = Aria_Daemon_V1_SystemTranscriptionEvent.with {
                $0.stage = stage
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.entryID = 42
                $0.text = text
            }
            controller.systemTranscription.handle(event)
            after.apply(event)
        }
        tell(.started)
        tell(.segmentTranscribed, text: "Morning.")
        controller.model.show(.liveTranscript)
        tell(.stopped)
        await gate.reached()
        XCTAssertEqual(controller.model.page, .liveTranscript)
        daemon.hasEntry = false
        daemon.isReadable = false
        gate.open()
        await eventually { after.last == nil }
        XCTAssertTrue(after.all.isEmpty)
        XCTAssertEqual(controller.model.page, .commands)

        controller.transcriptChanged(of: "call")
        XCTAssertEqual(controller.model.page, .commands)
    }

    func testWordsTakenBeforeTheFinalTextCloseTheLivePage() async {
        let ended = EndedSessionTests.Daemon()
        let after = EndedSessions(effects: ended.effects)
        after.apply(
            .with {
                $0.stage = .stopped
                $0.sessionID = "call"
                $0.transcriptPath = "/tmp/call.txt"
                $0.entryID = 42
            })
        let controller = PaletteController.stub(
            history: HistoryState(effects: Daemon().history), endedSessions: after)
        controller.model.show(.liveTranscript)
        controller.transcriptChanged(of: "call")
        await settled { controller.model.page == .entry }
        XCTAssertEqual(controller.model.page, .entry)
    }

    func testACallGoesByItsAppUntilItHasATitle() {
        var entry = Self.entry()
        XCTAssertEqual([entry.name, entry.heading], ["Morning.", "Transcript"], "a video is no call")
        entry.application = "Google Meet"
        XCTAssertEqual([entry.name, entry.heading], ["Google Meet call", "Google Meet call"])
        entry.title = "Release plan"
        XCTAssertEqual([entry.name, entry.heading], ["Release plan", "Release plan"])

        var dictation = HistoryItem(id: 1, created: .now, text: "Hello.", status: .success)
        dictation.application = "Notes"
        XCTAssertEqual(dictation.name, "Hello.")
    }

    func testATitleFromAriaShowsOnTheOpenPageAndSparesTheOneBeingTyped() async throws {
        let daemon = Daemon()
        let (controller, _) = await openTranscript(daemon)
        XCTAssertEqual(controller.transcriptTitle, "Google Meet call")

        let entry = try XCTUnwrap(controller.history.detail)
        for (title, typed, renames) in [("Release plan", "", []), ("Friday release", "Mine", ["Mine"])] {
            controller.perform(PaletteAction(kind: .rename(entry)))
            controller.model.renamingTitle = typed
            daemon.title = title
            controller.transcriptChanged(of: "call")
            await settled { controller.transcriptTitle == title }
            XCTAssertEqual(controller.transcriptTitle, title)
            XCTAssertTrue(controller.model.isRenaming)
            XCTAssertEqual(controller.model.renamingTitle, typed)
            controller.saveTitle()
            try await Task.sleep(for: .milliseconds(10))
            XCTAssertEqual(daemon.renames, renames)
        }
    }

    func testTheNoteWaitsForTheFinalTextAlsoFromARow() async {
        for (finalPass, read, offers) in [
            (SessionTranscript.FinalPass.done, HistoryItem.TranscriptRead.whole, true), (.waiting, .whole, false),
            (.done, .unavailable, nil),
        ] as [(SessionTranscript.FinalPass, HistoryItem.TranscriptRead, Bool?)] {
            let daemon = Daemon()
            (daemon.finalPass, daemon.read) = (finalPass, read)
            let controller = PaletteController.stub(
                history: HistoryState(effects: daemon.history), reader: .stub { _ in daemon.transcript })
            controller.perform(PaletteAction(kind: .runPrompt(on: Self.entry())))
            guard let offers else {
                await settled { controller.model.page == .entry }
                XCTAssertEqual(controller.model.page, .entry, "its page says that the file is gone")
                XCTAssertNil(controller.model.input)
                continue
            }
            await settled { controller.model.input != nil }
            XCTAssertNotNil(controller.model.input)
            XCTAssertEqual(controller.model.commands.contains(.builtInNote), offers)
        }
        let daemon = Daemon()
        let controller = PaletteController.stub(history: HistoryState(effects: daemon.history))
        controller.model.replace(isSystemTranscriptionRunning: true)
        controller.model.transcriptFile = URL(filePath: "/transcripts/call.txt")
        controller.perform(PaletteAction(kind: .runPrompt(on: Self.entry())))
        XCTAssertNotNil(controller.model.input)
        XCTAssertFalse(controller.model.commands.contains(.builtInNote), "the call still runs")

        let finishing = PaletteController.stub(history: HistoryState(effects: daemon.history))
        finishing.model.replace(sessions: [
            SavedSession(
                id: "call", startedAt: .now, state: .finishing, audioDeadline: nil, hasFinishFailed: false,
                entryID: 42)
        ])
        finishing.perform(PaletteAction(kind: .runPrompt(on: Self.entry())))
        XCTAssertNotNil(finishing.model.input)
        XCTAssertFalse(finishing.model.commands.contains(.builtInNote), "Aria still finishes a call that was cut short")
    }

    func testANoteDeletedElsewhereLeavesItsTab() async {
        let daemon = Daemon()
        let (controller, _) = await openTranscript(daemon)
        XCTAssertEqual(controller.tabs?.current, .result(7))
        daemon.results = []
        controller.transcriptChanged(of: "call")
        await settled { controller.tabs?.items.count == 1 }
        XCTAssertEqual(controller.tabs?.items.map(\.title), ["Transcript"])
        XCTAssertFalse(controller.actions.contains { $0.kind == .copyText(Self.note.text) })
    }

    func testAQuestionAfterItsChatWasDeletedUnseenStartsANewOne() async {
        let daemon = Daemon()
        let (controller, links) = await openTranscript(daemon)
        controller.model.followUp = "Who has the key?"
        controller.returnOnFollowUp()
        await settled { links.chat(on: 42) != nil }
        controller.chats.apply(
            .with {
                $0.ticket = 1
                $0.stage = .replied
                $0.text = "Ana."
            })
        controller.choose(.transcript)
        controller.model.followUp = "Since when?"
        controller.returnOnFollowUp()
        await settled { daemon.asked["Since when?"] != nil }
        controller.chats.apply(
            .with {
                $0.ticket = 2
                $0.stage = .failed
                $0.errorCode = .historyMissing
            })
        await settled { links.chat(on: 42) == nil }
        controller.choose(.transcript)
        controller.model.followUp = "And now?"
        controller.returnOnFollowUp()
        await settled { daemon.started.count == 2 }
        XCTAssertEqual(daemon.started.map(\.question), ["Who has the key?", "And now?"])
        XCTAssertEqual(daemon.asked.count, 1)
    }

    func testNothingIsOfferedToDeleteWhileThatCallRecords() {
        var model = PaletteModel()
        model.keepsHistory = true
        func deletes() -> Bool {
            let actions = PaletteActions(model: model, detail: Self.entry(), tabs: TranscriptTabs())
            return actions.all.first { $0.kind == .delete(Self.entry()) }?.isEnabled == true
        }
        model.open(entry: 42)
        XCTAssertTrue(deletes())
        XCTAssertTrue(model.commands.contains(.clearHistory))

        model.replace(isSystemTranscriptionRunning: true)
        XCTAssertFalse(model.commands.contains(.clearHistory))
        XCTAssertTrue(deletes(), "another call records")
        model.transcriptFile = URL(filePath: "/transcripts/call.txt")
        XCTAssertFalse(deletes())
    }

    func testATranscriptTooLongToQuoteGivesWayToTheResultOnScreen() {
        var model = PaletteModel()
        model.open(entry: 42)
        model.followUp = "Who has the key?"
        let long = Self.entry(text: String(repeating: "a", count: ChatAsk.quoteLimit + 1))
        var tabs = TranscriptTabs()
        tabs.show(results: [Self.note])
        XCTAssertEqual(
            PaletteActions(model: model, detail: long, tabs: tabs).followUpReturn,
            .start(quote: Self.note.text, entry: 42))
        XCTAssertEqual(
            PaletteActions(model: model, detail: Self.entry(), tabs: tabs).followUpReturn,
            .start(quote: "Morning.", entry: 42), "the whole transcript when it fits")

        tabs.choose(.transcript)
        let actions = PaletteActions(model: model, detail: long, tabs: tabs)
        XCTAssertNil(actions.followUpReturn)
        XCTAssertEqual(actions.askField, .off(hint: "Too long to ask about"))
    }

    func testReturnTypesAResultAndInstructionsTypedOnceCanBeKept() {
        var model = PaletteModel()
        model.open(entry: 42)
        var tabs = TranscriptTabs()
        tabs.show(results: [Self.note])
        var ran = PromptRun(
            promptName: "Note", source: .oneOff(instructions: "Shorten it."), input: Self.entry())
        ran.started(ticket: 1)
        ran.apply(
            .with {
                $0.ticket = 1
                $0.stage = .replied
                $0.text = Self.note.text
            })
        let onResult = PaletteActions(model: model, result: ran, detail: Self.entry(), hasFrontApp: true, tabs: tabs)
        XCTAssertEqual(onResult.followUpReturn, .type(Self.note.text))
        XCTAssertTrue(onResult.all.contains { $0.kind == .saveAsPrompt(instructions: "Shorten it.") })

        tabs.show(results: [PromptResult(id: 6, created: .now, promptName: "Note", text: "Ship."), Self.note])
        tabs.choose(.result(6))
        let onAnother = PaletteActions(model: model, result: ran, detail: Self.entry(), tabs: tabs)
        XCTAssertFalse(
            onAnother.all.contains { $0.kind == .saveAsPrompt(instructions: "Shorten it.") }, "another prompt wrote it")
    }

    func testReturnNeverTypesAWholeTranscriptAndAReplyingChatTakesNoQuestion() {
        var model = PaletteModel()
        model.open(entry: 42)
        let resting = PaletteActions(model: model, detail: Self.entry(), hasFrontApp: true, tabs: TranscriptTabs())
        XCTAssertNil(resting.followUpReturn)
        XCTAssertEqual(resting.askField, .on(hint: "Ask about this transcript"))
        XCTAssertEqual(resting.all.filter(\.isInFooter).map(\.id), ["copy"])

        model.followUp = "Who has the key?"
        let replying = PaletteActions(
            model: model, detail: Self.entry(), tabs: TranscriptTabs(), linkedChat: Self.chat,
            isLinkedChatReplying: true)
        XCTAssertNil(replying.followUpReturn)
        XCTAssertEqual(replying.askField, .off(hint: "Replying…"))
    }

    func testANoteThatEndedKeepsItsTabUntilItsResultIsRead() {
        var transcript = OpenTranscript(entry: 42)
        XCTAssertFalse(transcript.follow(note: "Note", hasChat: false))
        let older = PromptResult(id: 3, created: Self.note.created, promptName: "Follow-Up", text: "Hello.")
        transcript.take(results: [older])
        XCTAssertEqual(transcript.tabs.current, .note, "an older result moves nobody")

        XCTAssertTrue(transcript.follow(note: nil, hasChat: false))
        XCTAssertFalse(transcript.follow(note: nil, hasChat: false), "one read is enough")
        XCTAssertEqual(transcript.tabs.current, .note)
        transcript.take(results: [Self.note, older])
        XCTAssertEqual(transcript.tabs.items.map(\.title), ["Follow-Up", "Note", "Transcript"])
        XCTAssertEqual(transcript.tabs.current, .result(7))
    }
}
