import SwiftUI
import XCTest

@testable import Aria

final class PaletteTests: XCTestCase {
    private let prompts = (1...10).map { Aria_Daemon_V1_Prompt.stub(file: "/\($0).md") }

    private static func entry(_ id: UInt64, at seconds: TimeInterval) -> HistoryItem {
        HistoryItem(id: id, created: Date(timeIntervalSince1970: seconds), text: "Text \(id)", status: .success)
    }

    private func openModel(
        isSystemTranscriptionRunning: Bool = false, history: [HistoryItem]? = nil, query: String = ""
    ) -> PaletteModel {
        var model = PaletteModel()
        model.reset(prompts: prompts, isSystemTranscriptionRunning: isSystemTranscriptionRunning)
        model.query = query
        if let history {
            model.keepsHistory = true
            model.replace(history: .init(query: query, section: nil, items: history))
        }
        return model
    }

    func testThePaletteChordIsIgnoredWhileItsRunGoesAndOtherwiseToggles() {
        var gesture = PaletteGesture()
        XCTAssertEqual(gesture.press(isOpen: false) { _ in true }, .open)
        XCTAssertEqual(gesture.press(isOpen: true) { _ in true }, .close)

        gesture.chose("started")
        XCTAssertEqual(gesture.press(isOpen: false) { $0 == "started" }, .ignore)
        XCTAssertEqual(gesture.press(isOpen: false) { _ in false }, .open)
        XCTAssertEqual(gesture.press(isOpen: true) { _ in true }, .close)
    }

    func testOnlyTheFirstNinePromptsGetANumber() throws {
        let rows = openModel().commands

        XCTAssertEqual(rows.compactMap(\.number), Array(1...9))
        let tenth = try XCTUnwrap(rows.first { $0.action == .runPrompt(id: prompts[9].id) })
        XCTAssertNil(tenth.number)
    }

    func testNewDictationAndAskFollowTranscriptionAndClearHistoryShowsOnlyWithHistoryOn() {
        var model = openModel()
        XCTAssertEqual(model.commands.prefix(3).map(\.action), [.startTranscription, .startDictation, .startAsk])
        XCTAssertFalse(model.commands.contains { $0.action == .clearHistory })

        model.keepsHistory = true

        XCTAssertEqual(model.commands.last?.action, .clearHistory)
    }

    func testSearchingForAQRCodeFindsPhonePairing() {
        var model = openModel()
        model.query = "qr"

        XCTAssertEqual(model.commands.map(\.action), [.showPhonePairing])
    }

    @MainActor private static func microphones(chosen: String) throws -> [Setting] {
        var values = SettingValues(daemon: .with { $0.microphone = chosen })
        values.microphones = MicrophoneList(
            microphones: [.init(id: "airpods", label: "AirPods Pro")], current: .device("airpods"))
        return [Setting(.microphone, control: try XCTUnwrap(SettingsRow.microphone.control(in: values)))]
    }

    func testSearchingForMicFindsChooseMicrophone() {
        var model = openModel()
        model.query = "mic"

        XCTAssertEqual(model.commands.map(\.action), [.listOptions(.row(.microphone))])
    }

    @MainActor func testListingMicrophonesSelectsAndMarksTheChosenOneAndSearchNarrowsThem() throws {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.replace(settings: try Self.microphones(chosen: "airpods"))

        model.listOptions(of: .row(.microphone))

        XCTAssertEqual(model.items.compactMap(\.command?.title), ["Automatic", "System Default", "AirPods Pro"])
        XCTAssertEqual(
            model.selected?.command?.action, .changeSetting(.daemon(\.microphone, "airpods"), title: "Use"))
        XCTAssertEqual(model.selected?.spokenTitle, "AirPods Pro, chosen")
        XCTAssertNil(model.sectionList)
        XCTAssertNil(model.command(forNumber: 1), "digits stay with the search")
        model.query = "system"
        XCTAssertEqual(model.items.compactMap(\.command?.title), ["System Default"])
    }

    func testTheSettingsListComesBackWholeAfterAPromptCoversIt() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.replace(settings: [Setting(.prompts), Setting(.apps)])
        model.listSettings()
        model.moveSelection(by: 1)
        model.attach(Self.entry(1, at: 100))
        model.query = "polish"
        XCTAssertFalse(model.escape())
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.listing, .settings)
        XCTAssertEqual(model.commands.map(\.title), ["Prompts", "Apps"])
        XCTAssertEqual(model.selected?.command?.title, "Apps", "on the row it left")
    }

    @MainActor func testEscapeFromTheMicrophoneListBringsBackTheSearchBeforeClosing() throws {
        var model = openModel(history: [Self.entry(1, at: 100)], query: "/mic")
        model.replace(settings: try Self.microphones(chosen: Microphones.automatic))
        model.listOptions(of: .row(.microphone))
        model.query = "air"

        XCTAssertFalse(model.escape())
        XCTAssertTrue(model.isListingMicrophones, "the search clears first")
        XCTAssertFalse(model.escape())
        XCTAssertFalse(model.isListingMicrophones)
        XCTAssertEqual(model.query, "/mic")
        XCTAssertEqual(model.selected?.command?.action, .listOptions(.row(.microphone)))
        XCTAssertFalse(model.escape())
        XCTAssertTrue(model.escape())
    }

    func testThePhonePairingPageCopiesALiveCodeAndTurnsPairingOnWhileItIsOff() {
        var model = openModel()
        model.show(.phonePairing)
        let invite = PairingInvite(instanceName: "mac", code: "code", fingerprint: Data())
        let expiresAt = Date(timeIntervalSinceReferenceDate: 60)

        let live = PaletteActions(model: model, phonePairingStatus: .live(invite, expiresAt: expiresAt))
        XCTAssertEqual(
            live.all,
            [
                PaletteAction(kind: .copyPairingCode(invite, expiresAt: expiresAt), isInFooter: true),
                PaletteAction(kind: .turnOffPhonePairing, isEnabled: false),
            ])
        let off = PaletteActions(model: model, phonePairingStatus: .relayOff, canSwitchPhonePairing: false)
        XCTAssertEqual(off.all, [PaletteAction(kind: .turnOnPhonePairing, isInFooter: true, isEnabled: false)])
        XCTAssertNotEqual(off.all.first?.key, .return, "the Return that opened the page can’t turn pairing on")
        XCTAssertEqual(PaletteActions(model: model, phonePairingStatus: .restarting).all, [])
    }

    func testASectionShowsOnlyItsEntriesAndEscapeWidensItBeforeClosing() {
        var model = openModel(isSystemTranscriptionRunning: true, history: [Self.entry(1, at: 100)])
        model.show(section: .history(.dictation))

        XCTAssertNil(model.selected, "no selection from the previous section while loading")
        model.replace(history: .init(query: "", section: .dictation, items: [Self.entry(1, at: 100)]))
        XCTAssertEqual(model.items.map(\.id), ["entry-1"], "no commands, no live row")
        XCTAssertNil(model.command(forNumber: 1))
        model.query = "x"
        XCTAssertFalse(model.escape(), "the search clears first")
        XCTAssertEqual(model.section, .history(.dictation))
        XCTAssertFalse(model.escape(), "then the section widens")
        XCTAssertNil(model.section)
        XCTAssertTrue(model.escape())
    }

    func testHistoryOnOffersACommandForEachSection() {
        var model = openModel()
        model.keepsHistory = true

        let sections = model.commands.compactMap { command -> HistorySection? in
            if case .showHistory(let section) = command.action { section } else { nil }
        }
        XCTAssertEqual(sections, [.dictation, .systemTranscription, .chat])
    }

    func testARenameHoldsTheSelectionAndEscapeEndsItFirst() {
        var model = openModel()
        model.keepsHistory = true
        var named = Self.entry(1, at: 100)
        named.title = "Standup"
        model.replace(history: .init(query: "", section: nil, items: [named]))

        model.startRenaming(named)
        model.replace(history: .init(query: "", section: nil, items: [Self.entry(2, at: 200), named]))
        model.moveSelection(by: -1)
        model.select("entry-2")

        XCTAssertEqual(model.renamingTitle, "Standup")
        XCTAssertEqual(model.selected?.entry?.id, 1)
        XCTAssertFalse(model.escape())
        XCTAssertNil(model.renamingID)
        XCTAssertEqual(model.selected?.entry?.id, 1, "the first Esc only ends the rename")
    }

    func testAPromptInputListsOnlyPromptsAndLetsDigitsRunThem() {
        var model = openModel(history: [Self.entry(2, at: 200), Self.entry(1, at: 100)])
        model.show(section: .history(.dictation))

        model.attach(Self.entry(1, at: 100))

        XCTAssertEqual(model.items.compactMap(\.command?.action), prompts.map { .runPrompt(id: $0.id) })
        XCTAssertEqual(model.command(forNumber: 2)?.action, .runPrompt(id: prompts[1].id))
        model.query = "nothing like it"
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.runOneOff("nothing like it")])
    }

    func testEscapeDropsThePromptInputAndReselectsItsRowBeforeWideningTheSection() {
        var model = openModel(history: [])
        model.show(section: .history(.dictation))
        let entries = [Self.entry(2, at: 200), Self.entry(1, at: 100)]
        model.replace(history: .init(query: "", section: .dictation, items: entries))
        model.attach(Self.entry(1, at: 100))
        model.show(.result)

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands)
        XCTAssertNotNil(model.input, "the result page goes back to the prompts")
        XCTAssertFalse(model.escape())
        XCTAssertNil(model.input)
        XCTAssertEqual(model.selected?.entry?.id, 1)
        XCTAssertEqual(model.section, .history(.dictation))
    }

    func testEscapeFromPromptInputRestoresTheFilteredEntryBeforeReturn() {
        let entry = Self.entry(1, at: 100)
        var model = openModel(history: [Self.entry(2, at: 200), entry], query: "Text")
        model.select("entry-1")
        model.attach(entry)
        model.query = "summarize"

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.input, entry)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.query, "Text")
        XCTAssertEqual(model.selected, .entry(entry))
        XCTAssertEqual(PaletteActions(model: model).returnTitle(typingInto: nil), "Open")
    }

    func testEscapeFromPromptInputReselectsTheChatEvenAfterANewAsk() {
        let entry = Self.chatRow(1, at: 100)
        let other = Self.entry(3, at: 300)
        var model = openModel(history: [other, entry], query: "Text")
        model.moveSelection(by: 1)
        model.openChat()
        model.attach(entry)
        let newest = Self.chatRow(2, at: 200)
        model.replace(history: .init(query: "Text", section: nil, items: [other, newest]))

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .chat)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.selected?.historyItem, newest)
    }

    func testCommandDigitRunsThatPromptOnTheSelectedEntryWhateverIsTyped() {
        var model = openModel()
        XCTAssertNil(model.prompt(forNumber: 2), "a command row has nothing to run on")
        model.keepsHistory = true
        model.replace(history: .init(query: "", section: nil, items: [Self.entry(1, at: 100)]))

        model.query = "Text"
        model.replace(history: .init(query: "Text", section: nil, items: [Self.entry(1, at: 100)]))
        model.select("entry-1")

        XCTAssertEqual(model.prompt(forNumber: 2)?.promptID, prompts[1].id)
        XCTAssertEqual(model.prompt(forNumber: 2)?.entry.id, 1)
        XCTAssertNil(model.prompt(forNumber: 10), "only nine prompts have a number")
    }

    func testAnActionKeyMatchesItsChordWithCapsLockOnButNotWithAnotherModifier() {
        XCTAssertTrue(PanelKey.copy.matches(Self.key("c", [.command, .capsLock])))
        XCTAssertTrue(PanelKey.delete.matches(Self.key("\u{7F}", .command)))
        XCTAssertTrue(PanelKey.tab.matches(Self.key("\t", [])))
        XCTAssertFalse(PanelKey.copy.matches(Self.key("c", [.command, .shift])))
        XCTAssertFalse(PanelKey.copy.matches(Self.key("c", [])), "typing c searches")
        XCTAssertFalse(PanelKey.tab.matches(Self.key("\t", .shift)))
        XCTAssertTrue(PanelKey.next.matches(Self.key("n", [.control, .capsLock])))
    }

    func testOnlyAPressedDigitKeyIsADigitNotDictatedText() {
        XCTAssertEqual(PanelKey.digit(of: Self.key("2", [], code: 19)), 2)
        XCTAssertNil(PanelKey.digit(of: Self.key("2", [], code: 0)))
    }

    private static let utc: Calendar = {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = .gmt
        return calendar
    }()

    private static func threaded(_ id: UInt64, at seconds: TimeInterval, results: Int) -> HistoryItem {
        var entry = entry(id, at: seconds)
        entry.resultCount = results
        return entry
    }

    private static func result(_ id: UInt64) -> PromptResult {
        PromptResult(id: id, created: Date(timeIntervalSince1970: 0), promptName: "Summarize", text: "Short.")
    }

    private func modelWithThread() -> PaletteModel {
        var model = openModel(history: [Self.threaded(2, at: 200, results: 2), Self.entry(1, at: 100)])
        model.requestThread(of: 2, opens: true)
        model.replace(results: [Self.result(8), Self.result(7)], of: 2)
        return model
    }

    func testAnOpenThreadListsItsResultsRightUnderItsEntry() {
        var model = openModel(history: [Self.threaded(2, at: 200, results: 2), Self.entry(1, at: 100)])
        model.requestThread(of: 2, opens: true)
        model.replace(results: [Self.result(8), Self.result(7)], of: 2)

        XCTAssertEqual(model.items.map(\.id), ["entry-2", "result-8", "result-7", "entry-1"])
        XCTAssertEqual(model.selected?.id, "entry-2")
        XCTAssertNil(model.dayStarting(at: 3, calendar: Self.utc), "results don't break a day")
    }

    func testEscapeFoldsTheThreadFirstAndReselectsItsEntry() {
        var model = modelWithThread()
        model.moveSelection(by: 2)
        XCTAssertEqual(model.threadEntry?.id, 2, "a result opens or folds its own entry's thread")

        XCTAssertFalse(model.escape())

        XCTAssertFalse(model.isThreadOpen(of: 2))
        XCTAssertEqual(model.selected?.id, "entry-2")
    }

    func testTypingOrPickingASectionFoldsTheThread() {
        var model = modelWithThread()
        model.query = "x"
        XCTAssertNil(model.thread)

        model = modelWithThread()
        model.show(section: .history(.dictation))
        XCTAssertNil(model.thread)
    }

    func testOnlyAnEntryWithResultsHasAThreadToOpen() {
        var model = modelWithThread()
        model.foldThread()
        XCTAssertEqual(model.threadEntry?.id, 2)

        model.moveSelection(by: 1)

        XCTAssertNil(model.threadEntry)
    }

    func testTheSectionPillsStepRoundAndHideWithoutHistory() {
        var model = openModel()
        XCTAssertFalse(model.cycleSection(by: 1), "no pills while history is off")
        XCTAssertNil(model.section)

        model.keepsHistory = true
        XCTAssertTrue(model.cycleSection(by: 1))
        XCTAssertEqual(model.section, .history(.dictation))
        XCTAssertTrue(model.cycleSection(by: -2))
        XCTAssertEqual(model.section, .history(.chat), "back past All wraps round")

        model.startRenaming(Self.entry(1, at: 100))
        XCTAssertFalse(model.cycleSection(by: 1), "a rename keeps the key")
    }

    func testAnOpenEntrysKeysStepThroughItsThreadOldestFirst() {
        var model = modelWithThread()
        model.open(entry: 2)
        XCTAssertEqual(model.threadResults(of: 2).map(\.id), [7, 8])
        model.moveDetailFocus(by: -1, on: 2)
        XCTAssertNil(model.focusedResult(on: 2), "the entry is the first block")
        model.moveDetailFocus(by: 5, on: 2)
        XCTAssertEqual(model.focusedResult(on: 2)?.id, 8, "stops at the last result")
        XCTAssertNil(model.focusedResult(on: 1), "another entry's page rests on its own text")

        model.startRenaming(Self.entry(2, at: 200))
        model.moveDetailFocus(by: -1, on: 2)
        XCTAssertEqual(model.focusedResult(on: 2)?.id, 8, "a rename keeps the arrows")
        model.stopRenaming()

        model.show(.commands)
        model.open(entry: 2)

        XCTAssertNil(model.focusedResult(on: 2))
    }

    func testOnAnEntrysPageReturnTypesTheFocusedTextUntilAFollowUpQuotesIt() {
        var model = modelWithThread()
        model.open(entry: 2)
        let detail = Self.threaded(2, at: 200, results: 2)

        let resting = PaletteActions(model: model, detail: detail, hasFrontApp: true)
        XCTAssertEqual(resting.followUpReturn, .type("Text 2"))
        XCTAssertEqual(resting.returnTitle(typingInto: "Notes"), "Type into Notes")
        XCTAssertEqual(resting.askField, .on(hint: "Ask about this dictation"))

        model.followUp = "Make it shorter"
        XCTAssertEqual(
            PaletteActions(model: model, detail: detail, hasFrontApp: true).followUpReturn,
            .start(quote: "Text 2", entry: 2))
        model.moveDetailFocus(by: 1, on: 2)
        let onResult = PaletteActions(model: model, detail: detail, hasFrontApp: false)
        XCTAssertEqual(
            onResult.followUpReturn, .start(quote: "Short.", entry: 2), "the focused result, with no app in front")
        XCTAssertEqual(onResult.askField, .on(hint: "Ask about this result"))
        XCTAssertEqual(onResult.returnTitle(typingInto: nil), "Ask")
    }

    func testAChatsDraftWaitsWhileATextOpenedFromItTakesItsOwn() {
        var model = modelOnChatPage()
        model.followUp = "And the budget?"

        model.open(entry: 2)
        XCTAssertEqual(model.followUp, "", "the entry's field starts empty")
        model.followUp = "Shorter?"
        XCTAssertFalse(model.escape(), "Esc clears the entry's draft first")
        XCTAssertFalse(model.escape())

        XCTAssertEqual(model.page, .chat)
        XCTAssertEqual(model.followUp, "And the budget?")
    }

    func testAChatsReplyTakesNoFollowUpOnItsEntryButItsResultsDo() {
        var model = modelWithThread()
        model.open(entry: 2)
        model.followUp = "Shorter?"
        var ask = Self.threaded(2, at: 200, results: 2)
        ask.kind = .ask(reply: "Noon.")

        XCTAssertNil(PaletteActions(model: model, detail: ask, hasFrontApp: true).followUpQuote)
        XCTAssertEqual(
            PaletteActions(model: model, detail: ask).askField, .off(hint: "Select a result to ask about it"),
            "the field stays while the keys move between the reply and its results")
        model.moveDetailFocus(by: 1, on: 2)
        XCTAssertEqual(
            PaletteActions(model: model, detail: ask, hasFrontApp: true).followUpReturn,
            .start(quote: "Short.", entry: 2))
    }

    func testATooLongOrPartlyReadTextTakesNoFollowUp() {
        var model = openModel(history: [])
        model.open(entry: 2)
        model.followUp = "Shorter?"
        var long = Self.entry(2, at: 200)
        long.text = String(repeating: "a", count: ChatAsk.quoteLimit + 1)
        var partial = Self.entry(2, at: 200)
        partial.kind = .systemTranscription(transcript: "/t.txt", read: .truncated)

        let tooLong = PaletteActions(model: model, detail: long, hasFrontApp: true)
        let partlyRead = PaletteActions(model: model, detail: partial, hasFrontApp: true)

        XCTAssertEqual(tooLong.askField, .off(hint: "Too long to ask about"))
        XCTAssertNil(tooLong.followUpReturn)
        model.followUp = ""
        XCTAssertNil(
            PaletteActions(model: model, detail: long, hasFrontApp: true).followUpReturn,
            "too long to type, so Return offers nothing")
        XCTAssertNil(partlyRead.askField, "the title keeps the top, with nothing to ask about")
        XCTAssertNil(partlyRead.followUpReturn)
    }

    func testOpeningAnEntrysPageReadsItsThreadWithoutOpeningItInTheList() {
        var model = openModel(history: [Self.threaded(2, at: 200, results: 2), Self.entry(1, at: 100)])

        model.open(entry: 2)
        XCTAssertEqual(model.threadRequest, .init(entryID: 2, opens: false))
        model.replace(results: [Self.result(8), Self.result(7)], of: 2)

        XCTAssertEqual(model.threadResults(of: 2).map(\.id), [7, 8])
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.items.map(\.id), ["entry-2", "entry-1"], "back to a folded list")
    }

    func testAThreadReadAfterALaterRequestIsDropped() {
        var model = openModel(history: [Self.threaded(2, at: 200, results: 2), Self.threaded(1, at: 100, results: 1)])

        model.requestThread(of: 2, opens: true)
        model.requestThread(of: 1, opens: false)
        model.replace(results: [Self.result(8)], of: 2)

        XCTAssertNil(model.thread)
        XCTAssertEqual(model.threadRequest?.entryID, 1)
    }

    func testFoldingAThreadStillOpeningKeepsItFolded() {
        var model = openModel(history: [Self.threaded(2, at: 200, results: 2)])

        model.requestThread(of: 2, opens: true)
        XCTAssertFalse(model.foldThread())
        model.replace(results: [Self.result(8)], of: 2)

        XCTAssertFalse(model.isThreadOpen(of: 2))
    }

    func testWithNoPromptsAnEntryCannotBeAttached() {
        var model = PaletteModel()
        model.reset(prompts: [], isSystemTranscriptionRunning: false)

        let entry = Self.entry(1, at: 100)
        model.attach(entry)

        XCTAssertFalse(model.canAttach(entry))
        XCTAssertNil(model.input)
    }

    func testATranscriptAlwaysHasTheNoteFirst() {
        var model = PaletteModel()
        model.reset(prompts: [.stub(file: "/polish.md", id: "p1")], isSystemTranscriptionRunning: false)
        var transcript = Self.entry(1, at: 100)
        transcript.kind = .systemTranscription(transcript: "/call.txt", read: .whole)
        model.attach(transcript)
        XCTAssertEqual(model.commands.map(\.action), [.runBuiltInNote, .runPrompt(id: "p1")])
        XCTAssertEqual(model.commands.first?.title, "Note")
        XCTAssertEqual(ChatClient.replyRequest(entry: 1, source: .builtInNote).builtIn, .note)
        for name in ["note", "short note", "summary"] {
            model.query = name
            XCTAssertEqual(model.commands.first?.action, .runBuiltInNote, name)
        }

        model.reset(prompts: [], isSystemTranscriptionRunning: false)
        model.attach(transcript)
        XCTAssertEqual(model.commands.map(\.action), [.runBuiltInNote])
        model.reset(prompts: [.stub(file: "/polish.md", id: "p1")], isSystemTranscriptionRunning: false)
        model.attach(Self.entry(2, at: 100))
        XCTAssertEqual(model.commands.map(\.action), [.runPrompt(id: "p1")], "a dictation needs no note")
        model.reset(prompts: [.stub(file: "/polish.md", id: "p1")], isSystemTranscriptionRunning: false)
        model.attach(transcript, isFinal: false)
        XCTAssertEqual(model.commands.map(\.action), [.runPrompt(id: "p1")], "its text can still get better")
    }

    func testTheActionsListOpensOnlyWithActionsAndStopsAtItsEnds() {
        var model = openModel()
        model.toggleMenu(count: 0)
        XCTAssertNil(model.menuIndex)

        model.toggleMenu(count: 3)
        model.moveMenu(by: -1, count: 3)
        XCTAssertEqual(model.menuIndex, 0)
        model.moveMenu(by: 5, count: 3)
        XCTAssertEqual(model.menuIndex, 2)
        model.toggleMenu(count: 3)
        XCTAssertNil(model.menuIndex)
    }

    func testHoverSelectsOnlyFromAPointerMoveUntilTheNextKeyOrOpen() {
        var model = openModel()
        let third = model.items[2].id
        XCTAssertFalse(model.hoverSelects(third))

        model.followsPointer = true
        XCTAssertTrue(model.hoverSelects(third))
        model.select(third)
        XCTAssertFalse(model.hoverSelects(third))

        model.toggleMenu(count: 3)
        XCTAssertTrue(model.hoverSelectsMenu(at: 2))
        XCTAssertFalse(model.hoverSelectsMenu(at: 0))

        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        XCTAssertFalse(model.hoverSelects(third))
    }

    func testTheActionsListClosesWhenTheSelectionPageOrSearchChanges() {
        var model = openModel()
        model.toggleMenu(count: 3)
        model.moveSelection(by: 1)
        XCTAssertNil(model.menuIndex)

        model.toggleMenu(count: 3)
        model.query = "x"
        XCTAssertNil(model.menuIndex)

        model.toggleMenu(count: 3)
        model.show(.phonePairing)
        XCTAssertNil(model.menuIndex)
    }

    func testARefreshKeepsTheActionsListOpen() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.toggleMenu(count: 3)

        model.replace(history: .init(query: "", section: nil, items: [Self.entry(2, at: 200), Self.entry(1, at: 100)]))

        XCTAssertEqual(model.menuIndex, 0)

        model.moveSelection(by: 1)
        model.toggleMenu(count: 3)
        model.replace(skills: [.skill(name: "draft", assistantID: .codex)])
        XCTAssertEqual(model.menuIndex, 0)
        XCTAssertEqual(model.selected?.entry?.id, 1)
    }

    func testOpeningDropsAConfirmationLeftOpen() {
        var model = openModel()
        model.isConfirmingClear = true

        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)

        XCTAssertFalse(model.isConfirmingClear)
    }

    @MainActor
    func testTheRunningCallIsFoundAndReadAloudByTheNameItsRowShows() async {
        let controller = PaletteController.stub()
        controller.systemTranscription.handle(
            .with {
                $0.stage = .flowChanged
                $0.flow.sessionID = "call"
                $0.flow.callName = "Zoom"
                $0.flow.paused = true
            })
        await settled { controller.model.liveTranscript.title == "Zoom call" }

        for query in ["zoom", "live transcript"] {
            controller.model.query = query
            XCTAssertEqual(controller.model.selected?.command?.action, .showLiveTranscript, query)
        }
        XCTAssertEqual(controller.model.selected?.spokenTitle, "Zoom call, Paused")
    }

    func testACallNamedLateNeverPutsStopUnderAnOpenMenu() {
        var model = openModel(isSystemTranscriptionRunning: true, history: [Self.entry(1, at: 100)], query: "zoom")
        XCTAssertEqual(model.selected?.entry?.id, 1)
        model.toggleMenu(count: 3)

        model.replace(liveTranscript: .liveTranscript(name: "Zoom call"))
        XCTAssertEqual(model.selected?.command?.action, .showLiveTranscript)
        XCTAssertNil(model.menuIndex)

        model.toggleMenu(count: 3)
        model.replace(liveTranscript: .liveTranscript(name: "Zoom call", state: "Paused"))
        XCTAssertNotNil(model.menuIndex, "the row is the same")
    }

    func testACallNamedLateLeavesTheSelectionOnTheEntryBeingRenamed() {
        var entry = Self.entry(1, at: 100)
        entry.title = "Zoom meeting"
        var model = openModel(isSystemTranscriptionRunning: true, history: [entry], query: "zoom")
        XCTAssertEqual(model.selected, .entry(entry))
        model.startRenaming(entry)
        model.renamingTitle = "Planning"

        model.replace(liveTranscript: .liveTranscript(name: "Zoom call"))

        XCTAssertEqual(model.items.first?.command?.action, .showLiveTranscript)
        XCTAssertEqual(model.selected, .entry(entry))
        XCTAssertEqual(model.renamingTitle, "Planning")
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.selected, .entry(entry))
    }

    @MainActor
    func testTheSelectedCallSpeaksItsNewNameAndFinishingButLeavesPauseAndResumeToThePill() async throws {
        var spoken: [String] = []
        let announce: @MainActor (String) -> Void = { spoken.append($0) }
        try await withSearchField(announce: announce) { controller, editor, host in
            var event = Aria_Daemon_V1_SystemTranscriptionEvent.with {
                $0.stage = .flowChanged
                $0.sessionID = "call"
                $0.flow.sessionID = "call"
            }
            controller.systemTranscription.handle(event)
            try await waitForViews { spoken.last == "Transcript, Transcribing" }
            controller.model.moveSelection(by: 1)
            try await waitForViews { spoken.last == "Text 1" }
            spoken.removeAll()
            event.flow.callName = "Brave"
            controller.systemTranscription.handle(event)
            try await waitForViews { controller.model.liveTranscript.title == "Brave call" }
            host.layoutSubtreeIfNeeded()
            controller.model.moveSelection(by: -1)
            try await waitForViews { spoken.last == "Brave call, Transcribing" }
            event.flow.callName = "Zoom"
            controller.systemTranscription.handle(event)
            try await waitForViews { spoken.last == "Zoom call, Transcribing" }
            for paused in [true, false] {
                event.flow.paused = paused
                controller.systemTranscription.handle(event)
                let state = paused ? "Paused" : "Transcribing"
                try await waitForViews { controller.model.selected?.command?.detail == state }
                host.layoutSubtreeIfNeeded()
            }
            event.flow.ended = true
            controller.systemTranscription.handle(event)
            try await waitForViews { spoken.last == "Zoom call, Finishing" }
            XCTAssertEqual(spoken, ["Brave call, Transcribing", "Zoom call, Transcribing", "Zoom call, Finishing"])
            XCTAssertTrue(host.window?.firstResponder === editor)
        }
    }

    func testARunningSessionIsPinnedFirstAndSelectedInPlaceOfNewTranscription() {
        var model = openModel()
        XCTAssertEqual(model.commands.first?.action, .startTranscription)

        model.replace(isSystemTranscriptionRunning: true)

        XCTAssertEqual(model.selected?.command?.action, .showLiveTranscript)
        XCTAssertFalse(model.commands.contains { $0.action == .startTranscription })
    }

    func testASessionThatStartsOrEndsLeavesTheSelectionOnItsRow() {
        let entries = [3, 2, 1].map { Self.entry(UInt64($0), at: TimeInterval($0) * 100) }
        for section in [nil, HistorySection.dictation] {
            var model = openModel(history: entries)
            model.show(section: section.map(PaletteSection.history))
            model.replace(history: .init(query: "", section: section, items: entries))
            model.moveSelection(by: 2)
            XCTAssertEqual(model.selected?.entry?.id, 1)

            for isRunning in [true, false] {
                model.replace(isSystemTranscriptionRunning: isRunning)
                XCTAssertEqual(model.selected?.entry?.id, 1)
            }
        }
    }

    func testARefreshKeepsTheResultsOnAnOpenPageTheListLeavesOut() {
        let result = PromptResult(id: 9, created: .now, promptName: "Summarize", text: "Short")
        let listed = HistoryState.Results(query: "", section: nil, items: [Self.entry(2, at: 200)])
        var model = openModel(history: [Self.entry(2, at: 200)])
        model.open(entry: 1)
        model.replace(results: [result], of: 1)

        model.replace(history: listed)
        XCTAssertEqual(model.threadResults(of: 1), [result])
        model.replace(history: nil)
        XCTAssertEqual(model.threadResults(of: 1), [result])

        model.show(.commands)
        model.replace(history: listed)
        XCTAssertEqual(model.threadResults(of: 1), [])
    }

    func testShowingAnyPageStartsANewVisitButSearchingDoesNot() {
        var model = openModel(history: [Self.entry(1, at: 1), Self.entry(2, at: 2)])
        let opened = model.visit
        model.query = "Text"
        model.moveSelection(by: 1)
        XCTAssertEqual(model.visit, opened)

        model.open(entry: 1)
        let first = model.visit
        XCTAssertNotEqual(first, opened)
        model.open(entry: 2)
        XCTAssertNotEqual(model.visit, first, "another entry is another visit")

        let shown = model.visit
        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        XCTAssertNotEqual(model.visit, shown, "each opening is a new visit")
    }

    func testADictionaryNoticeShowsOnlyOnTheVisitItsEditBegan() {
        var model = openModel()
        let edited = model.visit
        model.show(.phonePairing)
        model.show(.commands)

        model.note(.failed("Couldn’t add it."), from: edited)
        XCTAssertNil(model.dictionaryNotice)

        model.note(.failed("Couldn’t add it."), from: model.visit)
        XCTAssertEqual(model.dictionaryNotice, .failed("Couldn’t add it."))
    }

    func testADigitRunsItsPromptOnlyOnTheCommandsPageWithNothingTyped() {
        var model = openModel(isSystemTranscriptionRunning: true)
        XCTAssertEqual(model.command(forNumber: 2)?.action, .runPrompt(id: prompts[1].id))

        model.query = "s"
        XCTAssertNil(model.command(forNumber: 2))

        model.query = ""
        model.show(.phonePairing)
        XCTAssertNil(model.command(forNumber: 2))
    }

    func testTypingFiltersTheRowsAndSelectsTheFirstMatch() {
        var model = openModel()
        model.moveSelection(by: 3)

        model.query = "sett"

        XCTAssertEqual(model.commands.map(\.action), [.openSettings(nil)])
        XCTAssertEqual(model.selected?.command?.action, .openSettings(nil))
    }

    func testTypingSettingsStillSelectsSettingsWhileSetupStepsAreLeft() {
        var model = openModel()
        model.replace(setupSteps: 1)

        for query in ["set", "/set", "sett"] {
            model.query = query
            XCTAssertEqual(model.selected?.command?.action, .openSettings(nil), query)
        }
        for query in ["set up", "/setup"] {
            model.query = query
            XCTAssertEqual(model.selected?.command?.action, .openSetup, query)
        }
    }

    func testSearchingAFeaturesNameFindsTheCommandThatStartsIt() {
        var model = openModel()

        model.query = "mac audio"
        XCTAssertEqual(model.commands.map(\.action), [.startTranscription])

        model.query = "question"
        XCTAssertEqual(model.commands.map(\.action), [.startAsk])

        model.query = "chat"
        XCTAssertEqual(model.commands.map(\.action), [.startAsk])
    }

    func testSearchingHistoryFindsEverySectionBeforeClearing() {
        var model = openModel()
        model.keepsHistory = true

        model.query = "history"

        XCTAssertEqual(
            model.commands.map(\.action),
            HistorySection.allCases.map { .showHistory($0) } + [.clearHistory])
    }

    func testASectionsFormerNameFindsItRatherThanStartingAChat() {
        var model = openModel()
        model.keepsHistory = true
        for (name, section) in [
            ("Dictation History", HistorySection.dictation), ("transcription history", .systemTranscription),
            ("chat hist", .chat),
        ] {
            model.query = name
            XCTAssertEqual(model.selected?.command?.action, .showHistory(section))
        }
        model.replace(skills: [.skill(name: "chat", assistantID: .claudeCode)])
        model.query = "/chat history"
        XCTAssertEqual(model.selected?.command?.action, .showHistory(.chat), "not a message to the skill")
    }

    func testTheAskCommandNamesTheChosenAssistant() {
        var model = openModel()
        let askTitle = { model.commands.first { $0.action == .startAsk }?.title }

        XCTAssertEqual(askTitle(), "Ask Your Assistant", "the daemon hasn't answered")
        model.assistantName = "Codex"
        XCTAssertEqual(askTitle(), "Ask Codex")
    }

    private let announcement = ReleaseAnnouncement(
        id: "accurate-model", title: "New Parakeet Version", detail: "Get even more accurate dictation",
        summary: "Get even more accurate dictation with Parakeet", destination: .speechModel)

    func testAnAnnouncementLeavesReturnOnTheUsualCommandOrHistoryEntry() {
        var model = openModel()
        model.announcement = announcement
        XCTAssertEqual(model.headerAnnouncement, announcement)
        XCTAssertEqual(model.selected?.command, .newTranscription)

        model.keepsHistory = true
        model.replace(history: .init(query: "", section: nil, items: [Self.entry(1, at: 100)]))
        XCTAssertEqual(model.headerAnnouncement, announcement)
        XCTAssertEqual(model.selected?.entry?.id, 1)
        model.announcement = nil
        XCTAssertNil(model.headerAnnouncement)
        XCTAssertEqual(model.selected?.entry?.id, 1)
    }

    func testAnAnnouncementStaysOutOfFocusedLists() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.announcement = announcement
        model.show(section: .history(.dictation))
        XCTAssertNil(model.headerAnnouncement)
        model.show(section: nil)
        model.attach(Self.entry(1, at: 100))
        XCTAssertNil(model.headerAnnouncement)
        model.reset(prompts: [], isSystemTranscriptionRunning: false)
        model.listOptions(of: .row(.microphone))
        XCTAssertNil(model.headerAnnouncement)
    }

    func testSearchingSetupFindsSetUpAndFinishSettingUpWhileStepsAreLeft() {
        var model = openModel()
        XCTAssertFalse(model.commands.contains(.finishSetup))

        model.replace(setupSteps: 2)
        model.query = "setup"
        XCTAssertEqual(model.commands.map(\.action), [.openSetup, .openSettings(.pane(.finishSetup))])

        model.replace(setupSteps: 0)
        XCTAssertEqual(model.commands.map(\.action), [.openSetup])
    }

    func testSetupStepsChangingKeepsTheSelectionOnItsRow() {
        var model = openModel()
        model.moveSelection(by: model.items.count)
        XCTAssertEqual(model.selected?.command, .setUp)

        model.replace(setupSteps: 1)
        XCTAssertEqual(model.selected?.command, .setUp)

        model.replace(setupSteps: 0)
        XCTAssertEqual(model.selected?.command, .setUp)
    }

    func testWritingBackTheSameSearchKeepsTheSelection() {
        var model = openModel()
        model.query = "s"
        model.moveSelection(by: 1)
        let selected = model.selected

        model.query = "s"

        XCTAssertEqual(model.selected, selected)
    }

    func testTheSelectionStopsAtBothEnds() {
        var model = openModel()
        model.moveSelection(by: -1)
        XCTAssertEqual(model.selected, model.items.first)

        model.moveSelection(by: 100)
        XCTAssertEqual(model.selected, model.items.last)
    }

    func testEscapeLeavesAPageThenClearsTheQueryThenCloses() {
        var model = openModel(isSystemTranscriptionRunning: true)
        model.query = "mac"
        model.show(.phonePairing)

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.query, "")
        XCTAssertTrue(model.escape())
    }

    @MainActor func testCommandCommaOpensSettingsWhateverIsTypedButOnlyOnTheCommandsPage() {
        var opened: [SettingsPaneRequest.Destination?] = []
        let controller = PaletteController.stub(openSettings: { opened.append($0) })
        let commandComma = Self.key(",", [.command, .capsLock])
        controller.model.query = "no match"
        XCTAssertFalse(controller.press(Self.key(",", [])))
        XCTAssertTrue(controller.press(commandComma))
        XCTAssertEqual(opened, [nil])

        controller.model.show(.phonePairing)
        XCTAssertFalse(controller.press(commandComma))
        controller.model.reset(prompts: [.stub(file: "/Draft.md")], isSystemTranscriptionRunning: false)
        controller.model.attach(Self.entry(1, at: 100))
        XCTAssertNotNil(controller.model.input)
        XCTAssertFalse(controller.press(commandComma), "a prompt input keeps the list to prompts")
        XCTAssertEqual(opened.count, 1)
    }

    func testWithNothingTypedSavedDictationsReplaceTheCommandsBelowTheLiveRow() {
        var model = openModel(isSystemTranscriptionRunning: true)
        model.replace(history: .init(query: "", section: nil, items: [Self.entry(2, at: 200), Self.entry(1, at: 100)]))
        XCTAssertEqual(model.items.compactMap(\.command), model.commands)

        model.keepsHistory = true

        XCTAssertEqual(model.items.first?.command?.action, .showLiveTranscript)
        XCTAssertEqual(model.items.dropFirst().compactMap(\.entry?.id), [2, 1])
        XCTAssertEqual(model.items.count, 3)
        XCTAssertEqual(model.command(forNumber: 1)?.action, .runPrompt(id: prompts[0].id))
    }

    func testSlashSearchPicksUpNewCommandsFromTheirTitlesAndKeywords() {
        let prompt = PaletteCommand(
            id: "prompt", title: "Write a summary", symbol: "text.bubble", number: nil, chord: nil,
            action: .runPrompt(id: "prompt"))
        let other = PaletteCommand(
            id: "other", title: "Condense", symbol: "text.bubble", number: nil, chord: nil,
            keywords: ["summary"], action: .runPrompt(id: "other"))
        for query in ["summary", "/SUMMARY"] {
            let search = PaletteCommandSearch(query, allowsSlash: true)
            XCTAssertEqual(search.results(in: [prompt, other]), [other, prompt])
        }
    }

    func testSearchPutsExactNamesFirstThenNamesWithAWordThatStartsWithTheText() {
        var model = openModel()
        model.canAddPrompt = true
        model.replace(skills: ["draft", "pair", "pr", "spr"].map { .skill(name: $0, assistantID: .claudeCode) })
        model.query = "/pair"
        XCTAssertEqual(model.commands.map(\.title), ["pair", "Pair Your iPhone"])
        model.query = "/PR"
        XCTAssertEqual(model.commands.map(\.title), ["pr", "New Prompt…", "Choose Assistant Model…", "spr"])
        model.query = "/pa"
        XCTAssertEqual(model.commands.map(\.title), ["Pair Your iPhone", "pair"], "a tie keeps the list's order")
        model.keepsHistory = true
        for query in ["dict", "dictation"] {
            model.query = query
            XCTAssertEqual(model.selected?.command?.action, .startDictation, "“Dictations” must not take its Return")
        }
    }

    func testSlashBrowsesCommandsWithoutHistoryOrDictionaryActions() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        let titles = model.commands.map(\.title)
        model.query = "/"
        XCTAssertEqual(model.items.compactMap(\.command?.title), titles)
        XCTAssertNil(model.sectionList)
        XCTAssertFalse(model.cycleSection(by: 1))
        XCTAssertNil(addAction(model))
        model.moveSelection(by: 1)
        XCTAssertEqual(model.selected?.command?.action, .startDictation)
        model.replace(history: .init(query: "", section: nil, items: [Self.entry(2, at: 200)]))
        XCTAssertEqual(model.selected?.command?.action, .startDictation)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.sectionList, .history)
        XCTAssertEqual(model.selected?.entry?.id, 2)
    }

    func testSlashUsesTheSameCommandTitlesAndKeywordsAsPlainSearch() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.assistantName = "Local Model"
        for query in ["model", " mic", "MAC audio", "qr", "history", "sett", "vocabulary"] {
            model.query = query
            let plain = model.commands
            XCTAssertFalse(plain.isEmpty)
            model.query = "/" + query
            XCTAssertEqual(model.items, plain.map(PaletteItem.command))
            XCTAssertEqual(model.selected?.command, plain.first)
        }
        model.query = "/no such command"
        XCTAssertNil(model.selected)
        XCTAssertTrue(PaletteActions(model: model).all.isEmpty)
    }

    @MainActor
    func testTypingContinuesAfterTextAriaPutInTheField() async throws {
        try await withSearchField { controller, editor, host in
            controller.model.query = "release"
            host.layoutSubtreeIfNeeded()
            try await waitForViews { editor.string == "release" }
            editor.insertText(" notes", replacementRange: editor.selectedRange())
            XCTAssertEqual(controller.model.query, "release notes")
        }
    }

    @MainActor
    func testEscapeRestoresTheModelCommandAndCommandEscapeStartsAFreshSearch() async throws {
        try await withSearchField { controller, editor, host in
            let owner: AnyObject? = editor.delegate
            let field = try XCTUnwrap(owner as? FocusingTextField)
            XCTAssertEqual(
                field.placeholderAttributedString?.string, "Type / for commands, search history, or start a chat")
            for text in ["/", "model"] {
                editor.insertText(text, replacementRange: editor.selectedRange())
                host.layoutSubtreeIfNeeded()
                XCTAssertTrue(host.window?.firstResponder === editor)
                let hint = field.subviews.compactMap { $0 as? NSTextField }.first
                XCTAssertEqual(hint?.stringValue, text == "/" ? "Search commands, prompts, and skills" : nil)
                XCTAssertEqual(field.accessibilityLabel(), "Search commands, prompts, and skills")
            }
            XCTAssertEqual(editor.string, "/model")
            XCTAssertEqual(controller.model.selected?.command?.action, .listModels)
            editor.doCommand(by: #selector(NSResponder.insertNewline(_:)))
            XCTAssertEqual(controller.model.listing, .models)
            XCTAssertEqual(controller.model.query, "")
            try controller.model.receiveCodex()
            XCTAssertTrue(controller.press(Self.key("\t", .control, code: 48)))
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(controller.model.section?.assistantID, .codex)

            XCTAssertTrue(controller.press(Self.key("\u{1B}", [], code: 53)))
            host.layoutSubtreeIfNeeded()
            XCTAssertNil(controller.model.listing)
            XCTAssertEqual(editor.string, "/model")
            XCTAssertEqual(controller.model.selected?.command?.action, .listModels)
            XCTAssertTrue(host.window?.firstResponder === editor)

            XCTAssertTrue(controller.press(Self.key("\t", [])))
            try controller.model.receiveCodex()
            XCTAssertTrue(controller.press(Self.key("\t", .control, code: 48)))
            controller.model.query = "gpt"
            host.layoutSubtreeIfNeeded()
            XCTAssertTrue(controller.press(Self.key("\u{1B}", .command, code: 53)))
            host.layoutSubtreeIfNeeded()
            XCTAssertNil(controller.model.catalogVisit)
            XCTAssertEqual(controller.model.sectionList, .history)
            XCTAssertEqual(editor.string, "")
            XCTAssertTrue(host.window?.firstResponder === editor)
        }
    }

    @MainActor
    func testEscapeRestoresTheHistoryCommandNotTheLastFilter() {
        let controller = PaletteController.stub()
        controller.model.keepsHistory = true
        controller.model.query = "/history"
        controller.model.moveSelection(by: 2)
        let chats = controller.model.selected
        XCTAssertEqual(chats?.command?.action, .showHistory(.chat))
        XCTAssertTrue(controller.press(Self.key("\t", [])))
        XCTAssertEqual(controller.model.historySection, .chat)
        XCTAssertTrue(controller.model.cycleSection(by: -1))
        controller.model.query = "notes"
        controller.escape()
        XCTAssertEqual(controller.model.historySection, .systemTranscription)
        controller.escape()
        XCTAssertEqual(controller.model.query, "/history")
        XCTAssertEqual(controller.model.selected, chats)
        controller.escape()
        XCTAssertEqual(controller.model.query, "")
        XCTAssertTrue(controller.model.escape())
    }

    @MainActor
    func testReturnStartsAnInlineSkillChatWithoutASecondReturn() async throws {
        let skill = ChatGuide.skill(name: "draft", assistantID: .claudeCode)
        try await withSearchField(skills: [skill]) { controller, editor, host in
            editor.insertText("/draft", replacementRange: editor.selectedRange())
            editor.insertText(" Write a reply", replacementRange: editor.selectedRange())
            host.layoutSubtreeIfNeeded()
            XCTAssertEqual(editor.string, "/draft Write a reply")
            XCTAssertEqual(controller.model.selected?.command?.action, .startChat("Write a reply", guide: skill))
            editor.doCommand(by: #selector(NSResponder.insertNewline(_:)))
            XCTAssertTrue(controller.isStartingChat)
            controller.model.query = ""
            XCTAssertFalse(controller.isStartingChat)
        }
    }

    @MainActor
    private func settle(_ host: NSView, for duration: Duration) async throws {
        try await Task.sleep(for: duration)
        host.layoutSubtreeIfNeeded()
    }

    @MainActor
    func testSlashShowsTheFirstCommandAfterTheListHasScrolled() async throws {
        // A short list hides scroll position errors because it always starts at the top.
        let skills = (1...30).map { ChatGuide.skill(name: "skill-\($0)", assistantID: .claudeCode) }
        try await withSearchField(skills: skills) { controller, _, host in
            let entries = (0..<10).map { Self.entry(UInt64(10 - $0), at: 1_000_000 - Double($0) * 9000) }
            controller.model.replace(history: .init(query: "", section: nil, items: entries))
            let list = try XCTUnwrap(host.firstDescendant(NSScrollView.self))
            try await settle(host, for: .milliseconds(300))
            controller.model.moveSelection(by: 9)
            try await settle(host, for: .milliseconds(300))
            XCTAssertGreaterThan(list.contentView.bounds.minY + list.contentInsets.top, PaletteBarMetrics.listInset)
            controller.model.query = "/"
            try await settle(host, for: .milliseconds(300))
            XCTAssertEqual(controller.model.selected, controller.model.items.first)
            let gap = -list.contentView.bounds.minY
            XCTAssertEqual(gap, PaletteBarMetrics.listInset, accuracy: 0.5)
        }
    }

    @MainActor
    func testTheHighlightFollowsTheSelectedRow() async throws {
        try await withSearchField(ground: .glass) { controller, _, host in
            controller.model.query = "/"
            @MainActor func highlight() async throws -> CGRect {
                try await settle(host, for: .milliseconds(400))
                let row = try XCTUnwrap(host.firstDescendant(GlassRowView.self))
                return row.convert(row.bounds, to: host)
            }
            let first = try await highlight()
            controller.model.moveSelection(by: 2)
            let third = try await highlight()

            XCTAssertEqual(first.height, PaletteRowMetrics.height, accuracy: 0.5)
            XCTAssertEqual(third.minY - first.minY, 2 * PaletteRowMetrics.height, accuracy: 0.5)
        }
    }

    @MainActor
    func testTheHighlightKeepsClearOfThePillsWhereverTheListScrolls() async throws {
        try await withSearchField(ground: .glass) { controller, _, host in
            let entries = (0..<20).map { Self.entry(UInt64(20 - $0), at: 1_000_000 - Double($0) * 9000) }
            controller.model.replace(history: .init(query: "", section: nil, items: entries))
            let list = try XCTUnwrap(host.firstDescendant(NSScrollView.self))
            @MainActor func gap() async throws -> CGFloat {
                try await settle(host, for: .milliseconds(120))
                let row = try XCTUnwrap(host.firstDescendant(GlassRowView.self))
                return row.convert(row.bounds, to: host).minY - list.convert(list.bounds, to: host).minY
            }
            _ = try await gap()
            controller.model.moveSelection(by: 15)
            _ = try await gap()
            for _ in 0..<15 {
                controller.model.moveSelection(by: -1)
                let gap = try await gap()
                XCTAssertGreaterThanOrEqual(gap, PaletteBarMetrics.listInset - 0.5)
            }

            let rest = list.contentView.bounds.minY
            let below = try await gap()
            list.contentView.scroll(to: CGPoint(x: 0, y: rest + below))
            list.reflectScrolledClipView(list.contentView)
            let scrolled = try await gap()
            XCTAssertGreaterThan(scrolled, 0)
        }
    }

    @MainActor
    func testPaneGroundRespectsTheGlassChoiceAndAccessibilitySettings() {
        XCTAssertEqual(
            PaneGround(isGlassEnabled: true, reduceTransparency: false, increaseContrast: false),
            WindowServerGlass.isAvailable ? .glass : .frost)
        XCTAssertEqual(
            PaneGround(isGlassEnabled: true, reduceTransparency: true, increaseContrast: false), .frost)
        XCTAssertEqual(
            PaneGround(isGlassEnabled: true, reduceTransparency: false, increaseContrast: true), .highContrast)
        XCTAssertEqual(
            PaneGround(isGlassEnabled: true, reduceTransparency: true, increaseContrast: true), .highContrast)
        XCTAssertEqual(
            PaneGround(isGlassEnabled: false, reduceTransparency: false, increaseContrast: false), .frost)
    }

    @MainActor
    private func withSearchField(
        skills: [ChatGuide] = [], ground: PaneGround = .frost,
        announce: @escaping @MainActor (String) -> Void = { _ in },
        _ check: @MainActor (PaletteController, NSTextView, NSView) async throws -> Void
    ) async throws {
        let app = AppDelegate()
        let controller = app.palette
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        controller.model.replace(skills: skills)
        controller.model.keepsHistory = true
        controller.model.replace(history: .init(query: "", section: nil, items: [Self.entry(1, at: 100)]))
        let host = NSHostingView(
            rootView: PaletteCommandsPage(
                controller: controller, systemTranscription: app.systemTranscriptionStatus, history: app.history,
                unsaved: app.unsavedTranscripts, chats: app.chats, microphones: controller.microphones,
                announce: announce
            ).paneGround(ground))
        let window = NSWindow(
            contentRect: NSRect(origin: NSPoint(x: -10000, y: -10000), size: PalettePanel.size),
            styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        XCTAssertFalse(window.isVisible)
        try await check(controller, XCTUnwrap(window.firstResponder as? NSTextView), host)
    }

    @MainActor
    func testCommandSearchDoesNotSendTheSlashOrFilterTextToHistory() {
        let app = AppDelegate()
        let controller = app.palette
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        controller.model.query = "report"
        XCTAssertEqual(app.history.query, "report")
        for query in ["/", "/m", "/model"] {
            controller.model.query = query
            XCTAssertEqual(app.history.query, "report")
        }
        controller.model.query = "model"
        XCTAssertEqual(app.history.query, "model")
        controller.model.query = "/microphone"
        controller.chooseSelected()
        XCTAssertTrue(controller.model.isListingMicrophones)
        XCTAssertEqual(controller.model.query, "")
        XCTAssertFalse(controller.model.escape())
        XCTAssertEqual(controller.model.query, "/microphone")
        XCTAssertEqual(app.history.query, "model")
        XCTAssertFalse(controller.model.escape())
        XCTAssertEqual(app.history.query, "")
    }

    func testSlashIsLiteralInsideHistorySectionsAndPromptInstructions() {
        let entry = Self.entry(1, at: 100)
        var model = openModel(history: [entry])
        model.show(section: .history(.dictation))
        model.query = "/settings"
        model.replace(history: .init(query: "/settings", section: .dictation, items: [entry]))
        XCTAssertEqual(model.items, [.entry(entry)])
        model.show(section: nil)
        model.attach(entry)
        model.query = "/model"
        XCTAssertEqual(model.selected?.command?.action, .runOneOff("/model"))
    }

    @MainActor
    func testInlineMessageOffersBothGuidesWithoutSearchingHistory() {
        let app = AppDelegate()
        let controller = app.palette
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/Draft.md")
        let skill = ChatGuide.skill(name: "draft", assistantID: .codex)
        controller.model.reset(prompts: [prompt], isSystemTranscriptionRunning: false)
        controller.model.assistantName = "Codex"
        controller.model.query = "/draft   Reply to Sam about /release"
        controller.model.replace(skills: [skill])

        XCTAssertEqual(controller.model.items.map(\.spokenTitle), ["Start New Chat, Prompt", "Start New Chat, Skill"])
        XCTAssertEqual(
            controller.model.selected?.command?.action,
            .startChat("Reply to Sam about /release", guide: .prompt(id: prompt.id, name: "Draft")))
        XCTAssertEqual(controller.model.sendCommand, controller.model.selected?.command)
        controller.model.moveSelection(by: 1)
        XCTAssertEqual(
            controller.model.selected?.command?.action, .startChat("Reply to Sam about /release", guide: skill))
        XCTAssertEqual(controller.model.sendCommand, controller.model.selected?.command)
        XCTAssertEqual(controller.returnTitle, "Send to Codex")
        XCTAssertEqual(app.history.query, "")
        XCTAssertNil(controller.model.unlistedWord)
    }

    func testInlineChatRequiresACompleteNameAndUsesTheLongestMatchingPrompt() {
        var model = openModel()
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/Draft reply.md")
        let guide = ChatGuide.prompt(id: prompt.id, name: prompt.name)
        let skill = ChatGuide.skill(name: "draft", assistantID: .claudeCode)
        model.replace(prompts: [prompt])
        model.query = "/draft"
        model.replace(skills: [skill])
        for query in ["/dra hello", "/drafting hello", "/unknown hello"] {
            model.query = query
            XCTAssertNil(model.selected)
        }
        model.query = "/draft    "
        XCTAssertEqual(model.selected?.command?.action, .useGuide(skill))
        model.query = "/draft reply"
        XCTAssertEqual(model.selected?.command?.action, .useGuide(guide))
        model.query = "/draft reply  Thanks  Sam"
        XCTAssertEqual(model.selected?.command?.action, .startChat("Thanks  Sam", guide: guide))
    }

    @MainActor
    func testSlashDistinguishesAPromptFromASkillWithTheSameName() {
        let app = AppDelegate()
        let controller = app.palette
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/draft.md")
        let skill = ChatGuide.skill(name: "draft", assistantID: .codex)
        controller.model.reset(prompts: [prompt], isSystemTranscriptionRunning: false)
        controller.model.query = "draft"
        XCTAssertEqual(controller.model.selected?.command?.action, .runPrompt(id: prompt.id))

        controller.model.query = "/dra"
        controller.model.replace(skills: [skill])
        XCTAssertEqual(controller.model.items.map(\.spokenTitle), ["draft, Prompt", "draft, Skill"])
        XCTAssertEqual(controller.returnTitle, "Use in Chat")
        controller.chooseSelected()
        XCTAssertEqual(controller.model.chatGuide, .prompt(id: prompt.id, name: "draft"))
        XCTAssertNil(controller.returnTitle)
        XCTAssertFalse(controller.model.escape())
        XCTAssertEqual(controller.model.query, "/dra")

        let unselected = controller.model.items[1]
        controller.choose(unselected)
        XCTAssertEqual(controller.model.chatGuide, skill)
        XCTAssertFalse(controller.model.escape())
        XCTAssertEqual(controller.model.selected, unselected, "a click picks a row the keys aren't on")
        controller.chooseSelected()
        XCTAssertEqual(controller.model.chatGuide, skill)
        controller.model.query = "settings"
        XCTAssertFalse(controller.model.searchesHistory)
        XCTAssertNil(controller.model.unlistedWord)
        XCTAssertEqual(controller.model.selected?.command?.action, .startChat("settings", guide: skill))
        XCTAssertEqual(app.history.query, "draft", "the message is not a search")
    }

    func testSkillsStayUntilTheAssistantChangesOrThePaletteOpensAgain() {
        var model = openModel()
        let skill = ChatGuide.skill(name: "draft", assistantID: .codex)
        let changes: [(inout PaletteModel) -> Void] = [
            { $0.assistantName = "Codex" },
            { $0.reset(prompts: [], isSystemTranscriptionRunning: false) },
        ]
        for change in changes {
            model.replace(skills: [skill])
            model.query = "note"
            model.show(.phonePairing)
            model.show(.commands)
            model.query = "/draft"
            XCTAssertEqual(model.selected?.command?.action, .useGuide(skill))
            change(&model)
            model.query = "/draft"
            XCTAssertNil(model.selected)
        }
    }

    @MainActor
    func testTypingSlashReadsTheSkillsAgainOnlyAfterAFailedRead() async throws {
        let controller = AppDelegate().palette
        let skill = ChatGuide.skill(name: "draft", assistantID: .codex)
        var reads = 0
        controller.listSkills = {
            reads += 1
            if reads == 1 { throw DaemonFailure.invalidResponse }
            return [skill]
        }
        controller.model.failSkillLoad()
        controller.model.query = "/dr"
        try await waitForViews { reads == 1 && controller.model.skillLoad == .failed }
        controller.model.query = ""
        controller.model.query = "/dr"
        try await waitForViews { controller.model.selected?.command?.action == .useGuide(skill) }
        controller.model.query = ""
        controller.model.query = "/"
        await Task.yield()
        XCTAssertEqual(reads, 2)
        XCTAssertEqual(controller.model.skillLoad, .idle)
    }

    @MainActor
    func testTabBeforeTheSkillsArriveNeverPicksOneLater() async throws {
        let controller = AppDelegate().palette
        let skill = ChatGuide.skill(name: "draft", assistantID: .codex)
        let gate = Gate()
        controller.listSkills = {
            await gate.wait()
            return [skill]
        }
        controller.tabMovesFocus = { true }
        controller.model.failSkillLoad()
        controller.model.query = "/dr"
        await gate.reached()
        XCTAssertEqual(controller.model.skillLoad, .loading)
        XCTAssertTrue(controller.press(Self.key("\t", [])))
        controller.chooseSelected()
        gate.open()
        try await waitForViews { controller.model.selected?.command?.action == .useGuide(skill) }
        XCTAssertNil(controller.model.chatGuide)
        XCTAssertEqual(controller.model.query, "/dr")
        XCTAssertFalse(controller.isStartingChat)
    }

    @MainActor
    func testSwitchingPillsSaysThePageThenTheRow() async throws {
        var spoken: [String] = []
        let announce: @MainActor (String) -> Void = { spoken.append($0) }
        try await withSearchField(announce: announce) { controller, _, _ in
            controller.model.replace(
                settings: [.language, .phonePairing].map {
                    Setting($0, control: .init(kind: .changesElsewhere(value: nil)))
                })
            controller.model.listSettings()
            try await waitForViews { spoken.last == "Language, Recognition" }
            controller.model.show(section: .settings(.pane(.phone)))
            try await waitForViews { spoken.last == "Phone, Phone pairing" }
            controller.model.show(section: .settings(.pane(.about)))
            try await waitForViews { spoken.last == "About" }
        }
    }

    @MainActor
    func testAHistoryPillIsSaidOnceItsRowsArrive() async throws {
        var spoken: [String] = []
        let announce: @MainActor (String) -> Void = { spoken.append($0) }
        try await withSearchField(announce: announce) { controller, _, host in
            let entry = Self.entry(2, at: 200)
            controller.model.show(section: .history(.dictation))
            host.layoutSubtreeIfNeeded()
            try await Task.sleep(for: .milliseconds(100))
            controller.model.replace(history: .init(query: "", section: .dictation, items: [entry]))
            try await waitForViews { !spoken.isEmpty }
            XCTAssertEqual(spoken, ["Dictations, \(entry.name)"])

            controller.model.show(section: .history(.chat))
            controller.model.replace(history: .init(query: "", section: .chat, items: []))
            try await waitForViews { spoken.last == "Chats" }
        }
    }

    @MainActor
    func testTabPicksASkillAndKeepsTheKeysInTheField() async throws {
        let skill = ChatGuide.skill(name: "draft", assistantID: .claudeCode)
        var spoken: [String] = []
        let announce: @MainActor (String) -> Void = { spoken.append($0) }
        try await withSearchField(announce: announce) { controller, editor, host in
            controller.model.assistantName = "Claude Code"
            controller.model.replace(skills: [skill])
            editor.insertText("/dr", replacementRange: editor.selectedRange())
            controller.tabMovesFocus = { true }
            XCTAssertTrue(controller.tabChoosesSelected)
            XCTAssertTrue(controller.press(Self.key("\t", [])))
            XCTAssertTrue(controller.press(Self.key("\t", [], isRepeat: true)))
            XCTAssertTrue(controller.press(Self.key("\t", [])), "a second press stays in the field")
            XCTAssertEqual(controller.model.chatGuide, skill)
            try await waitForViews { editor.string.isEmpty && spoken.last == "draft, Skill. Message Claude Code" }
            XCTAssertTrue(host.window?.firstResponder === editor)
            // The field's own placeholder can differ from the one its editor shows.
            let shownHint = "placeholderAttributedString"
            if editor.responds(to: NSSelectorFromString(shownHint)) {
                let hint = editor.value(forKey: shownHint) as? NSAttributedString
                XCTAssertEqual(hint?.string, "Message Claude Code")
            }
            editor.insertText("Thank Sam", replacementRange: editor.selectedRange())
            XCTAssertEqual(controller.model.selected?.command?.action, .startChat("Thank Sam", guide: skill))
            XCTAssertFalse(controller.isStartingChat)
            XCTAssertTrue(controller.press(Self.key("\u{1B}", .command)))
            host.layoutSubtreeIfNeeded()
            XCTAssertNil(controller.model.chatGuide)
            XCTAssertEqual(editor.string, "")
            editor.insertText("/dr", replacementRange: editor.selectedRange())
            XCTAssertEqual(controller.model.selected?.command?.action, .useGuide(skill))
        }
    }

    @MainActor
    func testReturnSendsTheMessageWithTheSkillTabPicked() async throws {
        let skill = ChatGuide.skill(name: "draft", assistantID: .claudeCode)
        var sent: [(text: String, context: ChatContext?)] = []
        var effects = Chats.Effects.live
        effects.resolve = { ChatTarget(workdir: "/code", assistantID: .claudeCode) }
        effects.start = { text, context, _, _, _ in
            sent.append((text, context))
            throw CancellationError()
        }
        let chats = Chats(effects: effects)
        let controller = PaletteController.stub(chats: chats)
        controller.model.replace(skills: [skill])
        controller.model.query = "/dr"
        XCTAssertTrue(controller.press(Self.key("\t", [])))
        controller.model.query = "hello"
        // An edit cancels opening the chat, which would show the palette on screen.
        let edit = chats.$followed.dropFirst().sink { _ in controller.model.query = "" }
        defer { edit.cancel() }
        controller.chooseSelected()
        try await waitForViews { !sent.isEmpty }
        XCTAssertEqual(sent.map(\.text), ["hello"])
        XCTAssertEqual(sent.first?.context, .guide(skill))
    }

    @MainActor
    func testTabPutsAPlainPromptInChatAndEscBringsBackTheSearch() {
        let controller = AppDelegate().palette
        let drafts = ["/Draft.md", "/Redraft.md"].map { Aria_Daemon_V1_Prompt.stub(file: $0) }
        controller.model.reset(prompts: drafts, isSystemTranscriptionRunning: false)
        controller.model.query = "dr"
        controller.model.moveSelection(by: 1)
        let row = controller.model.selected
        XCTAssertEqual(row?.command?.action, .runPrompt(id: drafts[1].id))
        XCTAssertEqual(controller.returnTitle, "Run Prompt")
        XCTAssertFalse(controller.tabChoosesSelected)

        XCTAssertTrue(controller.press(Self.key("\t", [])))
        XCTAssertEqual(controller.model.chatGuide, .prompt(id: drafts[1].id, name: "Redraft"))
        controller.model.query = "Thank Sam"
        XCTAssertFalse(controller.model.escape(), "the message clears first")
        XCTAssertNotNil(controller.model.chatGuide)
        XCTAssertFalse(controller.model.escape())
        XCTAssertEqual(controller.model.query, "dr")
        XCTAssertEqual(controller.model.selected, row)
    }

    func testTabRunsOnlyCommandsThatAddAChip() {
        var model = openModel(history: [])
        model.canAddPrompt = true
        model.query = "/"
        let chips = model.commands.filter(\.action.addsChip).map(\.title)
        XCTAssertEqual(
            chips,
            prompts.map(\.name) + ["Choose Microphone…", "Choose Assistant Model…", "Dictionary…"]
                + HistorySection.allCases.map(\.title))
        model.select(PaletteCommand.chooseMicrophone.id)
        XCTAssertTrue(PaletteActions(model: model).tabChoosesSelected)
        XCTAssertFalse(
            PaletteActions(model: model, dictation: .starting).tabChoosesSelected, "Return stops the recording")
    }

    @MainActor
    func testTabAttachesAnEntryAndWithNothingToPickLeavesTheSearchAlone() {
        let controller = AppDelegate().palette
        controller.model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        controller.model.keepsHistory = true
        let entry = Self.entry(1, at: 100)
        controller.model.replace(history: .init(query: "", section: nil, items: [entry]))
        XCTAssertTrue(controller.press(Self.key("\t", [])))
        XCTAssertEqual(controller.model.input, entry)
        controller.tabMovesFocus = { true }
        XCTAssertTrue(controller.press(Self.key("\t", [], isRepeat: true)), "a held Tab stays in the field")
        // If Tab wrongly ran the pairing row, it would only show a page.
        let searches: [(setUp: (inout PaletteModel) -> Void, movesFocus: Bool)] = [
            ({ _ in }, true),
            (
                {
                    XCTAssertFalse($0.escape())
                    $0.query = "pair your"
                }, true
            ),
            ({ $0.query = "/nothing" }, false),
        ]
        for search in searches {
            search.setUp(&controller.model)
            let before = controller.model
            controller.tabMovesFocus = { false }
            XCTAssertTrue(controller.press(Self.key("\t", [])))
            controller.tabMovesFocus = { true }
            XCTAssertEqual(controller.press(Self.key("\t", [])), !search.movesFocus)
            XCTAssertEqual(controller.model, before)
        }
    }

    func testAnUnrelatedChatKeepsTheGuidedDraftUntilItIsSent() {
        var model = openModel(history: [])
        let guide = ChatGuide.skill(name: "draft", assistantID: .codex)
        model.use(guide)
        model.query = "settings"

        model.openChat()
        XCTAssertFalse(model.searchesHistory)
        model.attach(Self.chatRow(1, at: 100))
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .chat)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.chatGuide, guide)
        XCTAssertEqual(model.selected?.command?.action, .startChat("settings", guide: guide))

        model.finishChatDraft()
        model.openChat()
        XCTAssertFalse(model.escape())
        XCTAssertNil(model.chatGuide)
        XCTAssertEqual(model.query, "")
        XCTAssertTrue(model.searchesHistory)
    }

    func testPromptAndSettingsSelectIndependentlyAndUseTheStoredPromptID() throws {
        var model = openModel()
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/settings.md", id: "settings")
        model.replace(prompts: [prompt])
        let row = try XCTUnwrap(model.command(forNumber: 1))
        model.select(PaletteCommand.settings.id)
        XCTAssertEqual(model.selected?.command?.action, .openSettings(nil))
        model.select(row.id)
        XCTAssertEqual(model.selected?.command?.action, .runPrompt(id: prompt.id))
        XCTAssertEqual(PaletteActions(model: model).all.first?.kind, .editPrompt(id: prompt.id))

        model.query = "/settings"
        XCTAssertEqual(model.selected?.command?.action, .useGuide(.prompt(id: prompt.id, name: prompt.name)))
        model.select(PaletteCommand.settings.id)
        XCTAssertEqual(model.selected?.command?.action, .openSettings(nil))
    }

    func testSendStartsAChatWhileReturnStillPrefersTheSelectedMatch() {
        var model = openModel(history: [Self.entry(1, at: 100)], query: "sett")
        model.assistantName = "Codex"

        XCTAssertEqual(model.sendCommand?.action, .startChat("sett"))
        XCTAssertEqual(model.selected?.command?.action, .openSettings(nil))
        model.moveSelection(by: 1)
        XCTAssertEqual(model.selected?.entry?.id, 1)
        model.moveSelection(by: 1)
        XCTAssertEqual(model.selected?.command?.action, .startChat("sett"))
        XCTAssertEqual(model.selected?.spokenTitle, "Start New Chat, Codex")
        XCTAssertEqual(
            PaletteActions(model: model, hasFrontApp: true).returnTitle(typingInto: "Notes"), "Send to Codex")
    }

    func testSendNeverTreatsFiltersOrPromptInstructionsAsQuestions() {
        var model = openModel()
        for query in [" \t\n", "/settings", "/unknown command"] {
            model.query = query
            XCTAssertNil(model.sendCommand, query)
        }
        model.show(section: .history(.dictation))
        XCTAssertFalse(model.canDictate)
        model.query = "lunch"
        XCTAssertNil(model.sendCommand)
        model.show(section: nil)
        model.attach(Self.entry(1, at: 100))
        XCTAssertFalse(model.canDictate)
        model.query = "Summarize"
        XCTAssertNil(model.sendCommand)
    }

    func testAnInvalidatedSelectionDoesNotFallThroughToStartNewChat() {
        var model = openModel(history: [Self.entry(1, at: 100)], query: "sett")
        model.moveSelection(by: 1)
        model.toggleMenu(count: 2)
        XCTAssertEqual(model.selected?.entry?.id, 1)

        model.replace(history: nil)

        XCTAssertNil(model.menuIndex)
        XCTAssertEqual(model.selected?.command?.action, .openSettings(nil))
    }

    func testAnEmptyHistoryStillShowsTheCommands() {
        let model = openModel(history: [])

        XCTAssertEqual(model.items.compactMap(\.command), model.commands)
    }

    func testTheSelectedRowNamesItselfForVoiceOver() {
        var model = openModel(history: [Self.entry(1, at: 100)], query: "sett")
        XCTAssertEqual(model.selected?.spokenTitle, "Settings…")

        model.moveSelection(by: 1)
        XCTAssertEqual(model.selected?.spokenTitle, "Text 1")
    }

    func testAThreadedEntryReadsItsResultCountInTheRightNumber() {
        XCTAssertEqual(PaletteItem.entry(Self.threaded(1, at: 100, results: 1)).spokenTitle, "Text 1, 1 result")
        XCTAssertEqual(PaletteItem.entry(Self.threaded(2, at: 100, results: 3)).spokenTitle, "Text 2, 3 results")
    }

    func testATopSelectionMovesToTheNewestEntryAHistoryLoadBrings() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        XCTAssertEqual(model.selected?.entry?.id, 1)

        model.replace(history: .init(query: "", section: nil, items: [Self.entry(2, at: 200), Self.entry(1, at: 100)]))

        XCTAssertEqual(model.selected?.entry?.id, 2)
    }

    func testARefreshKeepsTheSelectedDictationSelected() {
        var model = openModel(history: [Self.entry(2, at: 200), Self.entry(1, at: 100)])
        model.select("entry-1")

        let entries = [Self.entry(3, at: 300), Self.entry(2, at: 200), Self.entry(1, at: 100)]
        model.replace(history: .init(query: "", section: nil, items: entries))

        XCTAssertEqual(model.selected?.entry?.id, 1)
    }

    func testEachDayOfDictationsStartsWithItsTitle() {
        var calendar = Calendar(identifier: .gregorian)
        calendar.timeZone = TimeZone(identifier: "UTC")!
        let day: TimeInterval = 86_400
        let model = openModel(history: [Self.entry(3, at: day + 10), Self.entry(2, at: day + 5), Self.entry(1, at: 10)])

        let titled = model.items.indices.map { model.dayStarting(at: $0, calendar: calendar) }

        XCTAssertEqual(titled, [Date(timeIntervalSince1970: day), nil, Date(timeIntervalSince1970: 0)])
    }

    func testNewPromptFollowsThePromptsOnlyUnderTheLimit() {
        var model = openModel()
        XCTAssertFalse(model.commands.contains(.newPrompt))

        model.canAddPrompt = true

        let actions = model.commands.map(\.action)
        XCTAssertEqual(
            actions.firstIndex(of: .newPrompt), actions.firstIndex(of: .runPrompt(id: prompts[9].id)).map { $0 + 1 })
    }

    func testAPromptSavedWhileOpenShowsAndTheSelectionStaysOnItsRow() {
        var model = openModel()
        model.moveSelection(by: 4)
        let selected = model.selected?.id
        let added = Aria_Daemon_V1_Prompt.stub(file: "/new.md")

        model.replace(prompts: [added] + prompts)

        XCTAssertEqual(model.selected?.id, selected)
        XCTAssertTrue(model.commands.contains { $0.action == .runPrompt(id: added.id) })
    }

    func testAFailedEditPromptSaysWhyUntilTheSelectionMovesOrThePaletteOpensAgain() throws {
        var model = openModel()
        model.moveSelection(by: 4)
        let row = try XCTUnwrap(model.selected?.id)

        model.failToEdit(on: row, .offline)
        XCTAssertEqual(model.promptFailure, .offline)

        model.moveSelection(by: 1)
        model.moveSelection(by: -1)
        XCTAssertNil(model.promptFailure)

        model.failToEdit(on: row, .offline)
        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        XCTAssertNil(model.promptFailure)
    }

    func testEscapeLeavesAnUnchangedDraftButAsksBeforeDroppingAChangedOne() {
        var model = openModel()
        model.open(PromptDraft())
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands)
        XCTAssertNil(model.draft)

        model.open(PromptDraft())
        model.draft?.name = "Summary"
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .prompt)
        XCTAssertTrue(model.isConfirmingDiscard)

        model.discardDraft()
        XCTAssertEqual(model.page, .commands)
        XCTAssertNil(model.draft)
    }

    func testADraftKeptWhenThePaletteClosedComesBackForTheSamePromptOnly() {
        var model = openModel()
        model.open(PromptDraft())
        model.draft?.name = "Summary"

        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        XCTAssertEqual(model.page, .commands)
        model.open(PromptDraft())
        XCTAssertEqual(model.draft?.name, "Summary")

        model.discardDraft()
        model.open(PromptDraft())
        model.open(PromptDraft(editing: prompts[0], contents: .text("Fix it.")))
        XCTAssertEqual(model.draft?.id, prompts[0].id, "an unchanged draft gives way")
    }

    func testReturningToSearchKeepsUnsavedPromptEdits() {
        var model = openModel(query: "/new prompt")
        model.open(PromptDraft())
        model.draft?.name = "Summary"
        model.returnToSearch()
        XCTAssertEqual(model.page, .commands)
        XCTAssertEqual(model.query, "")
        model.open(PromptDraft())
        XCTAssertEqual(model.draft?.name, "Summary")
    }

    func testEditPromptShowsTheFileAsItIsNow() {
        var model = openModel()
        model.open(PromptDraft(editing: prompts[0], contents: .text("Fix it.")))
        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)

        model.open(PromptDraft(editing: prompts[0], contents: .text("Fix it well.")))

        XCTAssertEqual(model.draft?.instructions, "Fix it well.")
    }

    @MainActor
    private func controller(
        editing prompt: Aria_Daemon_V1_Prompt, settings: DaemonSettings,
        read: @escaping @MainActor (URL) -> String,
        save: @escaping (Aria_Daemon_V1_SavePromptRequest) async throws -> Aria_Daemon_V1_SavePromptResponse = { _ in
            .init()
        }
    ) async -> PaletteController {
        await settings.sync()
        let app = AppDelegate()
        let controller = PaletteController(
            prompts: app.promptHotkeys, ask: app.askShortcut, systemTranscription: app.systemTranscriptionStatus,
            history: app.history, chats: app.chats, unsaved: app.unsavedTranscripts,
            endedSessions: app.endedSessions,
            transcriptChats: app.transcriptChats, events: DaemonEvents(),
            setup: app.setupStatus, allSettings: .stub(), stats: app.stats,
            announcements: app.announcements,
            openSettings: { _ in }, openSetup: {}, showLiveTranscript: { _ in }, willOpen: {}, delivered: { _ in },
            openedByShortcut: {},
            readPromptFile: { .text(read($0)) }, promptChanges: PromptChanges(send: save))
        controller.track(settings)
        controller.model.open(PromptDraft(editing: prompt, contents: .text("Fix it.")))
        return controller
    }

    private func snapshot(of prompt: Aria_Daemon_V1_Prompt) -> Aria_Daemon_V1_SettingsSnapshot {
        .with { $0.settings.prompts.entries = [prompt] }
    }

    @MainActor
    func testAKeptDraftRereadsTheFileItUses() async {
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/Draft.md")
        let transport = FakeSettingsTransport()
        transport.snapshots = [snapshot(of: prompt)]
        let controller = await controller(editing: prompt, settings: DaemonSettings(transport: transport)) {
            $0.path == "/Other.md" ? "Other, edited." : "Fix it well."
        }
        controller.model.draft?.choose(URL(filePath: "/Other.md"), contents: .text("Other."))
        controller.model.open(PromptDraft())
        XCTAssertTrue(controller.model.isConfirmingDiscard)

        controller.keepDraft()

        await eventually { controller.model.draft?.instructions == "Other, edited." }
        XCTAssertEqual(controller.model.draft?.instructions, "Other, edited.")
    }

    @MainActor
    func testASaveRefusedOverANewerFileWarnsAndTheNextOneReplacesIt() async {
        let prompt = Aria_Daemon_V1_Prompt.stub(file: "/Draft.md")
        let transport = FakeSettingsTransport()
        transport.snapshots = [snapshot(of: prompt)]
        let controller = await controller(
            editing: prompt, settings: DaemonSettings(transport: transport), read: { _ in "Fix it well." },
            save: { request in
                guard request.expected == .expectedInstructions("Fix it well.") else {
                    throw DaemonFailure.refused(.promptChanged)
                }
                return .init()
            })
        controller.model.draft?.instructions = "Fix it now."

        controller.saveDraft()
        await eventually { controller.model.draft?.contents == .text("Fix it well.") }
        XCTAssertNotNil(controller.model.draft?.note)
        XCTAssertEqual(controller.model.draft?.instructions, "Fix it now.")

        controller.saveDraft()
        await eventually { controller.model.draft == nil }
        XCTAssertNil(controller.model.draft)
    }

    @MainActor
    func testAnOpenDraftFollowsARenameMadeElsewhere() async {
        var prompt = Aria_Daemon_V1_Prompt.stub(file: "/Draft.md")
        let transport = FakeSettingsTransport()
        let settings = DaemonSettings(transport: transport)
        let before = snapshot(of: prompt)
        prompt.name = "Renamed"
        transport.snapshots = [before, snapshot(of: prompt)]
        let controller = await controller(editing: before.settings.prompts.entries[0], settings: settings) { _ in
            "Fix it."
        }

        await settings.sync()

        XCTAssertEqual(controller.model.draft?.name, "Renamed")
        XCTAssertEqual(controller.model.draft?.hasChanges, false)
    }

    func testASaveEndsOnlyTheDraftItSaved() {
        var model = openModel()
        model.open(PromptDraft(instructions: "List them.", kind: .compose))
        model.draft?.name = "First"
        let saving = model.draft!
        model.discardDraft()
        model.open(PromptDraft(instructions: "Summarize.", kind: .compose))
        model.draft?.name = "Second"
        var response = Aria_Daemon_V1_SavePromptResponse()
        response.id = "first"
        response.file = "/p/First.md"

        model.finishSave(of: saving, with: .failure(.full))
        model.finishSave(of: saving, with: .success(response))

        XCTAssertEqual(model.draft?.name, "Second")
        XCTAssertNil(model.draft?.failure)
        XCTAssertTrue(model.draft?.isNew == true)

        let second = model.draft!
        model.finishSave(of: second, with: .success(response))
        XCTAssertNil(model.draft, "an unchanged draft closes once saved")
        XCTAssertEqual(model.page, .commands)
    }

    func testASaveThatEndsAfterThePageChangedClosesTheDraftButKeepsThePage() {
        var model = openModel()
        model.open(PromptDraft(instructions: "List them.", kind: .compose))
        let saving = model.draft!
        model.show(.phonePairing)

        model.finishSave(of: saving, with: .success(Aria_Daemon_V1_SavePromptResponse()))

        XCTAssertNil(model.draft)
        XCTAssertEqual(model.page, .phonePairing)
    }

    func testASaveThatEndsOnAReopenedPromptPageLeavesIt() {
        var model = openModel()
        model.open(PromptDraft())
        let saving = model.draft!
        model.reset(prompts: prompts, isSystemTranscriptionRunning: false)
        model.open(PromptDraft())

        model.finishSave(of: saving, with: .success(Aria_Daemon_V1_SavePromptResponse()))

        XCTAssertNil(model.draft)
        XCTAssertEqual(model.page, .commands, "the prompt page never shows without a draft")
    }

    func testOpeningAnotherDraftOverAChangedOneAsksFirst() {
        var model = openModel()
        model.open(PromptDraft(instructions: "List them.", kind: .compose))
        model.draft?.name = "Kept"

        model.open(PromptDraft(instructions: "Summarize.", kind: .compose), replacing: true)
        XCTAssertTrue(model.isConfirmingDiscard)
        model.keepDraft()
        XCTAssertEqual(model.draft?.name, "Kept")

        model.open(PromptDraft(editing: prompts[0], contents: .text("Fix it.")))
        XCTAssertTrue(model.isConfirmingDiscard)
        model.discardDraft()
        XCTAssertEqual(model.draft?.id, prompts[0].id)
        XCTAssertEqual(model.page, .prompt)
    }

    func testReturnTypesSavedTextButNotACommandOrAnEntryWithNothingToCopy() {
        var pending = Self.entry(1, at: 100)
        pending.status = .deletionPending
        let result = PromptResult(id: 1, created: .now, promptName: "Summarize", text: "Short")

        XCTAssertTrue(PaletteItem.entry(Self.entry(2, at: 100)).isTypable)
        XCTAssertTrue(PaletteItem.result(result).isTypable)
        XCTAssertFalse(PaletteItem.entry(pending).isTypable)
        XCTAssertFalse(PaletteItem.command(.settings).isTypable)
    }

    func testTypingWithAPromptInputAddsAOneOffRowLastAndAloneItIsSelected() {
        var model = openModel()
        model.attach(Self.entry(1, at: 100))
        XCTAssertFalse(model.commands.contains { $0.id == "one-off" })

        model.query = "  "
        XCTAssertFalse(model.commands.contains { $0.id == "one-off" })

        model.query = "list the action items"
        XCTAssertEqual(model.commands.map(\.action), [.runOneOff("list the action items")])
        XCTAssertEqual(model.selected?.command?.action, .runOneOff("list the action items"))

        model.query = prompts[0].name
        XCTAssertEqual(model.commands.last?.action, .runOneOff(prompts[0].name))
        XCTAssertEqual(model.selected?.command?.action, .runPrompt(id: prompts[0].id))
    }

    func testAWordListedTwiceIsOneRow() {
        let model = dictionaryModel(["db2", "vex16", "db2"])
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.listedWord("db2"), .listedWord("vex16")])
    }

    private func addAction(_ model: PaletteModel) -> PaletteAction? {
        PaletteActions(model: model, phonePairingStatus: .loading).all.first { $0.id == "add-word" }
    }

    func testASearchKeepsHistoryFirstAndOffersAddInTheFooter() {
        let model = openModel(history: [Self.entry(1, at: 100)], query: " Adzviser ")
        XCTAssertEqual(model.selected?.entry?.id, 1)
        XCTAssertEqual(addAction(model), PaletteAction(kind: .addWord("Adzviser"), isInFooter: true))
        XCTAssertEqual(addAction(model)?.key, .addWord)
    }

    func testASearchNeverTypesAPreviousResultAndStillOffersAdd() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.query = "Adzviser"
        XCTAssertEqual(model.selected?.command?.action, .startChat("Adzviser"))
        XCTAssertEqual(
            PaletteActions(model: model, phonePairingStatus: .loading).all,
            [PaletteAction(kind: .addWord("Adzviser"), isInFooter: true)])

        model.replace(history: .init(query: "Adzviser", section: nil, items: [Self.entry(2, at: 200)]))
        XCTAssertEqual(model.selected?.entry?.id, 2, "a search after a miss rests on its match")
    }

    func testAListedWordOffersNoAddAndAnUnreadListOffersAdd() {
        var model = openModel()
        model.query = "db2"
        XCTAssertEqual(addAction(model)?.kind, .addWord("db2"))

        model.read(dictionary: ["db2"], request: model.beginDictionaryRead())
        XCTAssertNil(addAction(model))
        XCTAssertEqual(model.selected?.command?.action, .startChat("db2"))
    }

    func testNothingTypedAPromptInputOrASectionOffersNoAdd() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.query = "  "
        XCTAssertNil(addAction(model))
        XCTAssertEqual(model.items.compactMap(\.command), model.commands)

        model.attach(Self.entry(1, at: 100))
        model.query = "Adzviser"
        XCTAssertNil(addAction(model))

        model = openModel(history: [Self.entry(1, at: 100)])
        model.show(section: .history(.dictation))
        model.query = "Adzviser"
        XCTAssertNil(addAction(model))

        model = openModel(history: [Self.entry(1, at: 100)])
        model.listOptions(of: .row(.microphone))
        model.query = "Adzviser"
        XCTAssertNil(addAction(model))
    }

    func testAnEditInFlightDisablesAdd() {
        var model = openModel()
        model.query = "Adzviser"
        let actions = PaletteActions(model: model, phonePairingStatus: .loading, isEditingDictionary: true)
        XCTAssertEqual(actions.all, [PaletteAction(kind: .addWord("Adzviser"), isInFooter: true, isEnabled: false)])
    }

    func testAnEditFlipsAddAndANewSearchClearsItsNotice() {
        var model = openModel()
        model.query = "Adzviser"
        model.record(.added("Adzviser"))
        model.note(.done(.added("Adzviser")), from: model.visit)
        XCTAssertNil(addAction(model))

        model.record(.removed("Adzviser"))
        XCTAssertEqual(addAction(model)?.kind, .addWord("Adzviser"))

        model.query = "db2"
        XCTAssertNil(model.dictionaryNotice)
    }

    func testAnEditDuringTheInitialReadPreservesOtherDictionaryWords() {
        var model = openModel()
        model.query = "Adzviser"
        let sent = model.beginDictionaryRead()
        model.record(.added("Adzviser"))
        XCTAssertTrue(model.read(dictionary: ["Vex"], request: sent))
        XCTAssertFalse(model.read(dictionary: ["Vex", "Adzviser"], request: sent))
        XCTAssertEqual(model.dictionaryWords, ["Vex", "Adzviser"])
        XCTAssertNil(addAction(model))
    }

    func testAReadThatIncludesTheEditsKeepsTheDaemonFileOrder() {
        var model = dictionaryModel(["A", "X"])
        let request = model.beginDictionaryRead()
        model.record(.removed("A"))
        model.record(.added("A"))
        model.record(.added("B"))
        XCTAssertTrue(model.read(dictionary: ["X", "A", "B"], request: request))
        XCTAssertEqual(model.dictionaryWords, ["X", "A", "B"])
        XCTAssertFalse(model.read(dictionary: ["X", "A", "B"], request: request))
    }

    func testOnlyTheLatestDictionaryReadCanPublish() {
        var model = openModel()
        let older = model.beginDictionaryRead()
        let newer = model.beginDictionaryRead()
        model.record(.removed("Vex"))
        XCTAssertTrue(model.read(dictionary: ["Vex", "db2"], request: newer))
        XCTAssertFalse(model.read(dictionary: ["Vex"], request: older))
        XCTAssertFalse(model.read(dictionary: ["db2"], request: newer))
        XCTAssertEqual(model.dictionaryWords, ["db2"])
    }

    func testAFailedReadAfterAnEditKeepsTheKnownWords() {
        var model = dictionaryModel(["Vex"])
        let request = model.beginDictionaryRead()
        model.record(.added("db2"))
        XCTAssertTrue(model.read(dictionary: ["Vex"], request: request))
        XCTAssertFalse(model.read(dictionary: nil, request: request))
        XCTAssertEqual(model.dictionaryWords, ["Vex", "db2"])

        model.read(dictionary: nil, request: model.beginDictionaryRead())
        XCTAssertNil(model.dictionaryWords)
    }

    private func dictionaryModel(_ words: [String]) -> PaletteModel {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.read(dictionary: words, request: model.beginDictionaryRead())
        model.listDictionary()
        return model
    }

    func testTheDictionaryListsItsWordsInFileOrderAndSearchNarrowsThem() {
        var model = dictionaryModel(["vex16", "Adzviser", "db2"])
        XCTAssertEqual(
            model.items.compactMap(\.command?.action),
            [.listedWord("vex16"), .listedWord("Adzviser"), .listedWord("db2")])

        model.query = "adz"
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.addWord("adz"), .listedWord("Adzviser")])
        XCTAssertEqual(model.selected?.command?.action, .listedWord("Adzviser"))

        model.query = "db2"
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.listedWord("db2")])
    }

    func testASelectedWordOffersRemoveOnCommandDeleteAndReturnDoesNothing() {
        let model = dictionaryModel(["db2"])
        let actions = PaletteActions(model: model, phonePairingStatus: .loading)
        XCTAssertEqual(actions.all, [PaletteAction(kind: .removeWord("db2"), isInFooter: true)])
        XCTAssertEqual(actions.all.first?.key, .delete)
        XCTAssertNil(actions.returnTitle(typingInto: nil))
    }

    func testTheDictionaryListOffersAddInTheFooterFromAnyRow() {
        var model = dictionaryModel(["db2"])
        model.query = "db"
        XCTAssertEqual(model.selected?.command?.action, .listedWord("db2"))
        XCTAssertEqual(
            PaletteActions(model: model, phonePairingStatus: .loading).all,
            [
                PaletteAction(kind: .removeWord("db2"), isInFooter: true),
                PaletteAction(kind: .addWord("db"), isInFooter: true),
            ])
    }

    func testAReadOrAnAddWhileListingShowsInTheList() {
        var model = openModel()
        model.listDictionary()
        model.read(dictionary: ["db2"], request: model.beginDictionaryRead())
        model.record(.added("Adzviser"))
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.listedWord("db2"), .listedWord("Adzviser")])
    }

    func testRemovingTheLastWordKeepsTheSelectionInRange() {
        var model = dictionaryModel(["db2", "vex16"])
        model.moveSelection(by: 1)
        model.record(.removed("vex16"))
        XCTAssertEqual(model.items.compactMap(\.command?.action), [.listedWord("db2")])
        XCTAssertEqual(model.selected?.command?.action, .listedWord("db2"))
    }

    func testEscapeClearsTheSearchThenLeavesTheDictionaryOnItsCommand() {
        var model = openModel(history: [Self.entry(1, at: 100)], query: "/dict")
        model.read(dictionary: ["db2"], request: model.beginDictionaryRead())
        model.listDictionary()
        model.query = "db"
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.query, "")
        XCTAssertFalse(model.escape())
        XCTAssertNil(model.listing)
        XCTAssertEqual(model.query, "/dict")
        XCTAssertEqual(model.selected?.command?.action, .listDictionary)
    }

    private static func replied(_ source: PromptSource) -> PromptRun {
        var result = PromptRun(promptName: "Prompt", source: source, input: entry(1, at: 100))
        result.started(ticket: 7)
        result.apply(
            .with {
                $0.ticket = 7
                $0.stage = .replied
                $0.text = "Done."
            })
        return result
    }

    private func resultActions(_ result: PromptRun) -> [PaletteAction.Kind] {
        var model = openModel()
        model.show(.result)
        return PaletteActions(model: model, result: result).all.map(\.kind)
    }

    func testAFollowUpOnAResultQuotesItsReplyFromTheEntryItRanOn() {
        var model = openModel()
        model.show(.result)
        model.followUp = "Shorter?"

        XCTAssertEqual(
            PaletteActions(model: model, result: Self.replied(.stored(id: "p"))).followUpReturn,
            .start(quote: "Done.", entry: 1))
    }

    func testOnlyAOneOffThatRepliedCanBeSavedAsAPrompt() {
        XCTAssertEqual(
            resultActions(Self.replied(.oneOff(instructions: "Shorter."))),
            [.copyText("Done."), .saveAsPrompt(instructions: "Shorter.")])
        XCTAssertEqual(resultActions(Self.replied(.stored(id: "p"))), [.copyText("Done.")])
        XCTAssertEqual(
            resultActions(
                PromptRun(
                    promptName: "Prompt", source: .oneOff(instructions: "Shorter."), input: Self.entry(1, at: 100))),
            [], "nothing while it runs")
    }

    func testOnlyAFailureThatCouldEndOtherwiseOffersTryAgain() {
        var retryable = PromptRun(promptName: "Prompt", source: .stored(id: "p"), input: Self.entry(1, at: 100))
        retryable.fail(PromptRun.Failure("Aria couldn’t run this prompt. Try again."))
        var final = PromptRun(promptName: "Prompt", source: .stored(id: "p"), input: Self.entry(1, at: 100))
        final.fail(PromptRun.Failure(code: .promptMissing))

        XCTAssertEqual(resultActions(retryable), [.retry])
        XCTAssertEqual(resultActions(final), [])
    }

    func testStopIsDisabledWhileTheSessionStops() {
        let model = openModel(isSystemTranscriptionRunning: true)
        XCTAssertEqual(model.selected?.command?.action, .showLiveTranscript)

        let running = PaletteActions(model: model).all
        let stopping = PaletteActions(model: model, isStopping: true).all

        XCTAssertEqual(running.map(\.kind), [.stop])
        XCTAssertEqual(running.map(\.isEnabled), [true])
        XCTAssertEqual(stopping.map(\.isEnabled), [false])
    }

    func testAListedEntryShowsOnlyRunPromptInTheFooter() {
        let model = openModel(history: [Self.entry(1, at: 100)])

        let footer = PaletteActions(model: model, hasFrontApp: true).all.filter(\.isInFooter)

        XCTAssertEqual(footer.map(\.id), ["run-prompt"])
    }

    func testReturnIsNamedForTypingOnlyWhenItTypesTheRow() {
        let model = openModel(history: [Self.entry(1, at: 100)])

        XCTAssertEqual(
            PaletteActions(model: model, hasFrontApp: true).returnTitle(typingInto: "Notes"), "Type into Notes")
        XCTAssertEqual(PaletteActions(model: model, hasFrontApp: false).returnTitle(typingInto: nil), "Open")
        XCTAssertEqual(
            PaletteActions(model: model, history: HistoryWork(isClearing: true), hasFrontApp: true)
                .returnTitle(typingInto: "Notes"),
            "Open", "nothing is typed while history clears")
    }

    func testTranscribeAgainIsOfferedOnlyOnTheOpenEntrysPage() {
        var entry = Self.entry(1, at: 100)
        entry.canRegenerate = true
        var model = openModel(history: [entry])
        XCTAssertFalse(PaletteActions(model: model).all.contains { $0.kind == .transcribeAgain })

        model.open(entry: entry.id)

        XCTAssertTrue(PaletteActions(model: model, detail: entry).all.contains { $0.kind == .transcribeAgain })
    }

    private static let chatKey = ChatKey(assistantID: .claudeCode, name: "c1")

    private static func chatRow(_ id: UInt64, at seconds: TimeInterval) -> HistoryItem {
        var row = entry(id, at: seconds)
        row.kind = .ask(reply: "Noon.")
        row.project = "/code/aria"
        row.chat = chatKey
        row.resultCount = 2
        return row
    }

    func testAChatRowTypesItsNewestReplyAndGoesAsAWhole() throws {
        let entry = Self.chatRow(2, at: 200)
        var model = openModel(history: [entry])
        let row = PaletteItem.chat(try XCTUnwrap(SavedChat(newest: entry)))
        XCTAssertEqual(model.items, [row])

        let actions = PaletteActions(model: model, hasFrontApp: true)

        XCTAssertTrue(actions.typesOnReturn(row), "as an entry's row does")
        XCTAssertEqual(actions.returnTitle(typingInto: "Notes"), "Type into Notes")
        XCTAssertEqual(
            actions.all.map(\.kind),
            [
                .copyEntry(entry), .renameChat(Self.chatKey),
                .deleteChat(Self.chatKey), .open(row),
            ])
        XCTAssertEqual(row.spokenTitle, "c1, chat", "the chat's name, not its newest question")
        XCTAssertNil(model.threadEntry, "its results stay with each ask")
        XCTAssertNil(model.prompt(forNumber: 1))
        model.openChat()
        XCTAssertEqual(model.page, .chat)
    }

    private static func repliedChat(question: String, reply: String) -> Chat {
        var ask = entry(2, at: 200)
        ask.kind = .ask(reply: reply)
        ask.text = question
        var chat = Chat(id: 1, key: chatKey, folder: "/code/aria")
        chat.merge(ChatPage(asks: [ask], older: nil))
        return chat
    }

    private func modelOnChatPage() -> PaletteModel {
        var model = openModel(history: [])
        model.openChat()
        return model
    }

    func testOnTheChatPageReturnTypesTheReplyUntilAFollowUpIsTyped() {
        var model = modelOnChatPage()
        let chat = Self.repliedChat(question: "Text 2", reply: "Noon.")

        let actions = PaletteActions(model: model, chat: chat, hasFrontApp: true)

        XCTAssertEqual(actions.followUpReturn, .type("Noon."))
        XCTAssertEqual(actions.returnTitle(typingInto: "Notes"), "Type into Notes")
        XCTAssertEqual(actions.all.filter(\.isInFooter).map(\.kind), [.copyText("Noon.")], "Return names typing")
        XCTAssertNil(
            PaletteActions(model: model, chat: chat, hasFrontApp: false).followUpReturn,
            "no app to type into")
        XCTAssertEqual(actions.all.first { $0.kind == .typeText("Noon.") }?.key, .typeText)
        XCTAssertEqual(actions.all.first { $0.kind == .copyText("Noon.") }?.key, .copy)
        XCTAssertEqual(actions.all.map(\.id), ["copy", "type", "run-prompt", "rename", "delete-chat"])

        model.followUp = "And dinner?"
        let typed = PaletteActions(model: model, chat: chat, hasFrontApp: true)
        XCTAssertEqual(typed.followUpReturn, .send)
        XCTAssertEqual(typed.returnTitle(typingInto: "Notes"), "Send")

        model.followUp = ""
        model.keepsHistory = false
        let unsaved = PaletteActions(model: model, chat: chat, hasFrontApp: true)
        XCTAssertEqual(unsaved.all.map(\.id), ["copy", "type"], "nothing saved to run on or delete")
    }

    func testAChatShowsItsNameAndRenamesInPlace() throws {
        let entry = Self.chatRow(2, at: 200)
        var model = openModel(history: [entry])
        let chat = try XCTUnwrap(SavedChat(newest: entry))
        XCTAssertEqual(chat.name, "c1")
        XCTAssertEqual(PaletteItem.chat(chat).spokenTitle, "c1, chat")

        model.startRenaming(Self.chatKey)

        XCTAssertTrue(model.isRenaming)
        XCTAssertEqual(model.renaming, .chat(Self.chatKey))
        XCTAssertNil(model.renamingID, "no entry is being renamed")
        XCTAssertEqual(model.renamingTitle, "c1")
        XCTAssertTrue(PaletteActions(model: model, hasFrontApp: true).all.isEmpty, "the field has the keys")
        XCTAssertFalse(model.escape(), "Esc ends the rename")
        XCTAssertFalse(model.isRenaming)
    }

    func testTheKeysStepThroughQuestionsAndRepliesAndStopAtTheEnds() {
        var chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        chat.append(ChatAsk(live: 1, question: "And dinner?"))
        let asks = chat.asks
        var selection = MessageSelection()
        XCTAssertTrue(selection.isResting)
        XCTAssertEqual(selection.selected(in: asks).map(\.side), [.reply], "the newest reply")

        selection.move(by: -1, extending: false, in: asks)
        XCTAssertEqual(selection.selected(in: asks), [ChatMessage(ask: asks[1].id, side: .question)])
        selection.move(by: -1, extending: false, in: asks)
        XCTAssertEqual(selection.text(in: asks), "Noon.")
        selection.move(by: -5, extending: false, in: asks)
        XCTAssertEqual(selection.text(in: asks), "Text 2", "the first question, and no further")
        XCTAssertFalse(selection.isResting)
    }

    func testShiftExtendsASelectionAndItsTextJoinsInOrderWithoutAReplyStillRunning() {
        var chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        chat.append(ChatAsk(live: 1, question: "And dinner?"))
        let asks = chat.asks
        var selection = MessageSelection()
        selection.move(by: -3, extending: false, in: asks)

        selection.move(by: 1, extending: true, in: asks)
        selection.move(by: 1, extending: true, in: asks)
        XCTAssertEqual(selection.text(in: asks), "Text 2\n\nNoon.\n\nAnd dinner?")
        selection.move(by: 1, extending: true, in: asks)
        XCTAssertEqual(selection.selected(in: asks).count, 4)
        XCTAssertEqual(selection.text(in: asks), "Text 2\n\nNoon.\n\nAnd dinner?", "the running reply has no text yet")

        XCTAssertTrue(selection.collapse(in: asks))
        XCTAssertEqual(selection.selected(in: asks).count, 1)
        XCTAssertFalse(selection.collapse(in: asks), "one already")

        selection.selectAll(in: asks)
        XCTAssertEqual(selection.selected(in: asks).count, 4)
        selection.move(by: -1, extending: false, in: asks)
        XCTAssertEqual(selection.selected(in: asks).count, 1, "a plain move drops the rest")
    }

    func testASelectionWhoseAskLeftFallsBackToTheNewestMessage() {
        var chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        chat.append(ChatAsk(live: 1, question: "And dinner?"))
        var model = modelOnChatPage()
        model.messageSelection.move(by: -1, extending: false, in: chat.asks)
        XCTAssertEqual(model.messageSelection.text(in: chat.asks), "And dinner?")

        var saved = Self.entry(3, at: 300)
        saved.kind = .ask(reply: "At seven.")
        saved.text = "And dinner?"
        var replaced = chat
        replaced.replace([.live(1)], with: ChatPage(asks: [saved], older: nil))
        XCTAssertEqual(model.messageSelection.focusedAsk(in: replaced.asks)?.id, .saved(3), "saved under a new id")
        XCTAssertEqual(
            PaletteActions(model: model, chat: replaced, hasFrontApp: true).all.first?.kind, .copyText("At seven."))

        let removed = Array(chat.asks.dropLast())
        XCTAssertEqual(model.messageSelection.text(in: removed), "Noon.")
    }

    func testARangeWhoseAnchorsAskLeftKeepsItsCursorAlone() {
        var chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        chat.append(ChatAsk(live: 1, question: "And dinner?"))
        var selection = MessageSelection()
        selection.move(by: -1, extending: false, in: chat.asks)
        selection.move(by: -1, extending: true, in: chat.asks)
        XCTAssertEqual(selection.text(in: chat.asks), "Noon.\n\nAnd dinner?")

        XCTAssertEqual(selection.text(in: Array(chat.asks.dropLast())), "Noon.")
    }

    func testCopyAndReturnTakeTheSelectedQuestionAlone() {
        var model = modelOnChatPage()
        let chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        model.messageSelection.move(by: -1, extending: false, in: chat.asks)

        let actions = PaletteActions(model: model, chat: chat, hasFrontApp: true)

        XCTAssertEqual(actions.all.first?.kind, .copyText("Text 2"))
        XCTAssertEqual(actions.followUpReturn, .type("Text 2"))
    }

    func testCopyCodeShowsOnlyForASelectedReplyWithCode() {
        let reply = "Run:\n\n```\nls\n```"
        let chat = Self.repliedChat(question: "How?", reply: reply)
        var model = modelOnChatPage()
        func copyCode() -> PaletteAction? {
            PaletteActions(model: model, chat: chat).all.first { $0.kind == .copyCode("ls") }
        }
        XCTAssertEqual(copyCode()?.isInFooter, false)
        model.messageSelection.move(by: -1, extending: false, in: chat.asks)
        XCTAssertNil(copyCode(), "the question has the keys")
    }

    func testARowWhoseChatRepliesOffItsPageCanStopIt() throws {
        var model = openModel(history: [Self.entry(1, at: 100), Self.chatRow(2, at: 200)])
        var quoting = Chat(id: 1, key: Self.chatKey, folder: "/code/aria", quote: "Text 1")
        quoting.append(ChatAsk(live: 1, question: "Shorter?", from: 1))
        let stop = PaletteAction(kind: .stopAsk(Self.chatKey), isInFooter: true)

        model.select("entry-1")
        XCTAssertTrue(PaletteActions(model: model, replying: quoting).all.contains(stop), "the entry it quotes")
        XCTAssertFalse(PaletteActions(model: model).all.contains(stop), "nothing replying")
        let chatRow = try XCTUnwrap(model.items.first { if case .chat = $0 { true } else { false } })
        model.select(chatRow.id)
        let onChatRow = PaletteActions(model: model, replying: quoting).all
        XCTAssertTrue(onChatRow.contains(stop), "its own row")
        XCTAssertEqual(onChatRow.first { $0.id == "delete-chat" }?.isEnabled, false, "it refuses a delete")
    }

    func testStopShowsOnlyWhileAChatTheDaemonNamedReplies() {
        let model = modelOnChatPage()
        var unnamed = Chat(id: 1, key: nil, folder: "/code/aria")
        unnamed.append(ChatAsk(live: 1, question: "When is lunch?"))
        var named = Self.repliedChat(question: "Text 2", reply: "Noon.")
        named.append(ChatAsk(live: 2, question: "And dinner?"))

        let stops = { (chat: Chat) in
            PaletteActions(model: model, chat: chat).all.contains { $0.kind == .stopAsk(Self.chatKey) }
        }

        XCTAssertFalse(stops(unnamed), "nothing to stop it by yet")
        XCTAssertTrue(stops(named))
        XCTAssertFalse(stops(Self.repliedChat(question: "Text 2", reply: "Noon.")))
    }

    func testAskFollowsUpOnlyInTheChatOnScreen() {
        var model = openModel(history: [])
        let chat = Self.repliedChat(question: "Text 2", reply: "Noon.")
        XCTAssertEqual(model.askTarget(shown: chat), .new, "the commands page")

        model.openChat()
        XCTAssertEqual(model.askTarget(shown: chat), .followUp(Self.chatKey))

        model.open(entry: 2)
        XCTAssertEqual(model.askTarget(shown: chat), .new, "an ask's entry page")
        XCTAssertFalse(model.escape())
        model.attach(Self.chatRow(2, at: 200))
        XCTAssertEqual(model.askTarget(shown: chat), .new, "the prompts to run on an ask")
        model.show(.result)
        XCTAssertEqual(model.askTarget(shown: chat), .new, "a prompt's result")

        model.openChat()
        XCTAssertNil(model.input, "the chat shows with no prompt input left over")
    }

    func testEscapeFromAPageOpenedOnTheChatGoesBackToIt() {
        var model = openModel(history: [Self.entry(1, at: 100)])
        model.openChat()
        model.open(entry: 2)

        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .chat)

        model.attach(Self.chatRow(2, at: 200))
        model.show(.result)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands, "the result goes back to the prompts")
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .chat)
        XCTAssertNil(model.input)

        model.followUp = "And dinner?"
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.followUp, "", "a typed follow-up clears first")
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands)
        XCTAssertFalse(model.returnsToChat)
        model.open(entry: 1)
        XCTAssertFalse(model.escape())
        XCTAssertEqual(model.page, .commands, "an entry opened from the list goes back to it")
    }

    @MainActor
    func testCommandEscapeLeavesTheActionsAndTheChatWithoutBringingBackItsInput() {
        let controller = PaletteController.stub()
        controller.model = openModel(history: [Self.entry(1, at: 100)], query: "notes")
        controller.model.openChat()
        controller.model.followUp = "chat draft"
        controller.model.attach(Self.chatRow(2, at: 200))
        controller.model.show(.result)
        controller.model.followUp = "follow-up"
        controller.model.toggleMenu(count: 2)

        XCTAssertTrue(controller.press(Self.key("\u{1B}", .command)))
        XCTAssertNil(controller.model.menuIndex)
        XCTAssertNil(controller.model.input)
        XCTAssertFalse(controller.model.returnsToChat)
        XCTAssertEqual(controller.model.page, .commands)
        XCTAssertTrue(controller.model.escape(), "no hidden text or navigation left to undo")
    }

    func testAnUnlabeledSessionPointsAtWhatAddsLabels() {
        XCTAssertEqual(UnlabeledSpeakersNote.Fix(.absent(size: "26.5 MB")), .download, "even while it runs")
        XCTAssertEqual(UnlabeledSpeakersNote.Fix(.onDisk), .nextTranscription, "downloaded during the session")
        XCTAssertEqual(UnlabeledSpeakersNote.Fix(.external), .settingsFile)
        XCTAssertEqual(UnlabeledSpeakersNote.Fix(.unknown), .download, "promises nothing it hasn't checked")
    }
}
