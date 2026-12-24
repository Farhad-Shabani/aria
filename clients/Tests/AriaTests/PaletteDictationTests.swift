import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaletteDictationTests: XCTestCase {
    private typealias Record =
        @MainActor (@escaping @MainActor (UInt64) -> Void, @escaping @MainActor () -> Void) async throws
        -> DictationClient.Outcome

    private static let heard = DictationClient.Outcome.heard(.init(text: "settings", ownVoice: true))
    private static let typed = StatusEvents.dictation(.recording, recording: 9) { $0.route = .deliver }

    private func palette(
        chats: Chats? = nil, ask: PressController? = nil,
        record: @escaping Record,
        stop: @escaping @MainActor (UInt64) async throws -> Void = { _ in XCTFail("Nothing asked to stop") },
        latePresses: @escaping @MainActor () async -> Void = {}
    ) -> PaletteController {
        let app = AppDelegate()
        return PaletteController(
            prompts: app.promptHotkeys, ask: ask ?? app.askShortcut, systemTranscription: app.systemTranscriptionStatus,
            history: app.history, chats: chats ?? app.chats, unsaved: app.unsavedTranscripts, events: DaemonEvents(),
            setup: app.setupStatus, settingsHealth: app.settingsHealth, announcements: app.announcements,
            openSettings: { _ in }, openSetup: {}, delivered: { _ in }, openedByShortcut: {},
            dictation: PaletteDictation(effects: .init(record: record, stop: stop, latePresses: latePresses)))
    }

    private func recording(_ id: UInt64, until gate: Gate) -> Record {
        { opened, _ in
            opened(id)
            await gate.wait()
            return Self.heard
        }
    }

    private func openChat() -> Chats {
        var effects = Chats.Effects.live
        effects.pending = { _ in [] }
        effects.ask = { _, _, _, _, _ in
            XCTFail("Dictation must not send")
            return 0
        }
        let chats = Chats(effects: effects)
        chats.open(ChatKey(assistantID: .codex, name: "draft"), folder: nil)
        return chats
    }

    func testReturnStopsOnlyThisRecordingAndLeavesAnUnsentDraft() async throws {
        let gate = Gate()
        var stopped: [UInt64] = []
        let controller = palette(
            record: recording(42, until: gate),
            stop: { id in
                stopped.append(id)
                gate.open()
            })

        // No row is selected here, so a broken Return can't run a real command.
        let guide = ChatGuide.skill(name: "draft", assistantID: .codex)
        controller.model.use(guide)
        XCTAssertNil(controller.model.selected)
        controller.toggleDictation()
        await gate.reached()
        XCTAssertEqual(controller.returnTitle, "Stop Dictation")
        controller.chooseSelected()
        controller.chooseSelected()
        try await waitForViews { controller.dictation.phase == .idle }

        XCTAssertEqual(stopped, [42])
        XCTAssertEqual(controller.model.sendCommand?.action, .startChat("settings", guide: guide))
        XCTAssertFalse(controller.isStartingChat)
    }

    func testALateStopNeverSendsTheWords() async throws {
        for typesOn in [false, true] {
            let late = Gate()
            let chats = openChat()
            let controller = palette(chats: chats, record: { _, _ in Self.heard }, latePresses: late.wait)
            controller.model.openChat()
            controller.toggleDictation()
            try await waitForViews { controller.dictation.phase != .starting }
            guard controller.dictation.phase == .landed(by: .palette) else { return XCTFail("Send is offered at once") }
            await late.reached()
            XCTAssertEqual(controller.inputButton, .dictation)
            XCTAssertFalse(controller.canReturnOnFollowUp)
            controller.toggleDictation()
            controller.returnOnFollowUp()
            XCTAssertEqual(controller.model.followUp, "settings")
            if typesOn { controller.model.followUp = "settings now" } else { late.open() }
            try await waitForViews { controller.inputButton == .sendFollowUp }
            XCTAssertTrue(controller.canReturnOnFollowUp)
            late.open()
        }
    }

    func testALateClickNeverSendsWhatTheAriaKeyTyped() async throws {
        let late = Gate()
        let controller = palette(chats: openChat(), record: { _, _ in Self.heard }, latePresses: late.wait)
        controller.model.openChat()
        controller.dictation.apply(Self.typed, typesHere: true)
        controller.model.followUp = "release"
        controller.dictation.apply(StatusEvents.dictation(.delivered), typesHere: true)
        guard controller.dictation.phase == .landed(by: .daemon) else { return XCTFail("Send is offered at once") }
        await late.reached()
        XCTAssertEqual(controller.inputButton, .dictation)
        XCTAssertTrue(controller.canReturnOnFollowUp, "Return Sends presses Return itself")
        late.open()
        try await waitForViews { controller.inputButton == .sendFollowUp }
    }

    func testAHeldReturnActsOnceButStillTypesNewLinesInAPrompt() throws {
        func pressReturn(_ characters: String, isRepeat: Bool) throws -> NSEvent {
            try XCTUnwrap(
                NSEvent.keyEvent(
                    with: .keyDown, location: .zero, modifierFlags: [], timestamp: 0, windowNumber: 0, context: nil,
                    characters: characters, charactersIgnoringModifiers: characters, isARepeat: isRepeat, keyCode: 36))
        }
        let controller = palette(chats: openChat(), record: { _, _ in Self.heard })
        controller.model.openChat()
        for key in ["\r", "\u{3}"] {
            XCTAssertFalse(controller.press(try pressReturn(key, isRepeat: false)), "the field takes it")
            XCTAssertTrue(controller.press(try pressReturn(key, isRepeat: true)))
        }
        controller.model.open(PromptDraft(instructions: "Summarize", kind: .compose), replacing: true)
        XCTAssertFalse(controller.press(try pressReturn("\r", isRepeat: true)))
    }

    func testAPauseStopsOfferingStopWhileAriaTranscribes() async throws {
        let gate = Gate()
        let controller = palette(record: { opened, transcribing in
            opened(1)
            transcribing()
            await gate.wait()
            return Self.heard
        })
        controller.toggleDictation()
        XCTAssertEqual(controller.returnTitle, "Starting Dictation")
        XCTAssertFalse(controller.canChooseSelected)
        await gate.reached()
        XCTAssertEqual(controller.dictation.phase, .transcribing(1, by: .palette))
        XCTAssertEqual(controller.returnTitle, "Transcribing")
        XCTAssertFalse(controller.canChooseSelected)
        controller.toggleDictation()
        gate.open()
        try await waitForViews { controller.model.query == "settings" }
    }

    func testAFailedStopCanBeTriedAgain() async throws {
        let gate = Gate()
        var attempts = 0
        let controller = palette(
            record: recording(1, until: gate),
            stop: { _ in
                attempts += 1
                if attempts == 1 { throw DaemonFailure.timeout }
                gate.open()
            })
        controller.toggleDictation()
        await gate.reached()
        controller.toggleDictation()
        try await waitForViews { controller.dictation.failure != nil }
        XCTAssertEqual(controller.dictation.phase, .recording(1, by: .palette))
        controller.toggleDictation()
        XCTAssertNil(controller.dictation.failure)
        try await waitForViews { controller.model.query == "settings" }
    }

    func testAChatKeepsTheTranscriptAsAnUnsentDraft() async throws {
        let chats = openChat()
        let controller = palette(chats: chats, record: { _, _ in Self.heard })
        controller.model.query = "previous search"
        controller.model.openChat()
        controller.toggleDictation()
        try await waitForViews { controller.dictation.phase == .idle }

        XCTAssertEqual(controller.model.followUp, "settings")
        XCTAssertEqual(controller.model.query, "previous search")
        XCTAssertTrue(controller.canReturnOnFollowUp)
        XCTAssertTrue(chats.shown?.asks.isEmpty == true)
    }

    func testARecordingCanStillStopOnceTheChatTakesNoFollowUp() async throws {
        let chats = openChat()
        let gate = Gate()
        var stopped: [UInt64] = []
        let controller = palette(
            chats: chats,
            record: recording(7, until: gate),
            stop: { id in
                stopped.append(id)
                gate.open()
            })
        controller.model.openChat()
        controller.toggleDictation()
        await gate.reached()
        chats.close()
        XCTAssertFalse(chats.takesFollowUp)
        XCTAssertEqual(controller.inputButton, .dictation)
        controller.returnOnFollowUp()
        try await waitForViews { controller.dictation.phase == .idle }
        XCTAssertEqual(stopped, [7])
        XCTAssertEqual(controller.model.followUp, "settings")
        XCTAssertNil(controller.inputButton)
    }

    func testEditingOrLeavingTheFieldDiscardsALateTranscript() async throws {
        let guide = ChatGuide.skill(name: "draft", assistantID: .codex)
        let onSearch: [(PaletteController) -> Void] = [
            { $0.model.query = "typed" }, { $0.model.show(section: .dictation) }, { $0.model.use(guide) },
            { $0.model.openChat() }, { $0.escape() },
        ]
        let onChat: [(PaletteController) -> Void] = [{ $0.model.followUp = " " }, { $0.model.leaveChat() }]
        for (change, startsInChat) in onSearch.map({ ($0, false) }) + onChat.map({ ($0, true) }) {
            let gate = Gate()
            var wasCancelled: Bool?
            let controller = palette(
                chats: openChat(),
                record: { opened, _ in
                    opened(1)
                    await gate.wait()
                    wasCancelled = Task.isCancelled
                    return Self.heard
                })
            if startsInChat { controller.model.openChat() }
            controller.toggleDictation()
            await gate.reached()
            change(controller)
            XCTAssertEqual(controller.dictation.phase, .idle)
            gate.open()
            try await waitForViews { wasCancelled != nil }
            XCTAssertEqual(wasCancelled, true)
            XCTAssertNotEqual(controller.model.query, "settings")
            XCTAssertNotEqual(controller.model.followUp, "settings")
        }
    }

    func testANewRecordingWaitsForTheCancelledOneToEnd() async throws {
        let gate = Gate()
        var started = 0
        let controller = palette(record: { _, _ in
            started += 1
            if started == 1 { await gate.wait() }
            return Self.heard
        })
        controller.toggleDictation()
        await gate.reached()
        controller.escape()
        controller.toggleDictation()
        for _ in 0..<10 { await Task.yield() }
        XCTAssertEqual(started, 1)
        XCTAssertEqual(controller.dictation.phase, .starting)
        gate.open()
        try await waitForViews { controller.model.query == "settings" }
        XCTAssertEqual(started, 2)
    }

    func testAskWaitsForTheCancelledRecordingToEnd() async throws {
        let gate = Gate()
        var asked = false
        let ask = PressController(
            events: DaemonEvents(),
            operation: .prompt(
                id: "ask",
                canRun: {
                    asked = true
                    return false
                }, started: { _ in }, refused: { _, _ in }))
        let controller = palette(
            ask: ask,
            record: { _, _ in
                await gate.wait()
                return Self.heard
            })
        controller.toggleDictation()
        await gate.reached()
        controller.run(.ask(nil))
        for _ in 0..<10 { await Task.yield() }
        XCTAssertFalse(asked)
        gate.open()
        try await waitForViews { asked }
    }

    func testTheButtonStopsWhatTheAriaKeyRecordsIntoTheField() async throws {
        var stopped: [UInt64] = []
        let controller = palette(
            record: { _, _ in
                XCTFail("The key is recording already")
                return Self.heard
            }, stop: { stopped.append($0) })
        let dictation = controller.dictation
        dictation.apply(Self.typed, typesHere: false)
        XCTAssertEqual(dictation.phase, .idle)
        dictation.apply(StatusEvents.dictation(.recording) { $0.route = .transcriptOnly }, typesHere: true)
        XCTAssertEqual(dictation.phase, .idle)

        dictation.apply(Self.typed, typesHere: true)
        controller.model.query = "release"
        XCTAssertEqual(controller.inputButton, .dictation)
        XCTAssertNotEqual(controller.returnTitle, "Stop Dictation")
        controller.toggleDictation()
        controller.toggleDictation()
        XCTAssertEqual(dictation.phase, .transcribing(9, by: .daemon))
        try await waitForViews { !stopped.isEmpty }
        XCTAssertEqual(stopped, [9])

        dictation.apply(StatusEvents.dictation(.delivered), typesHere: true)
        try await waitForViews { dictation.phase == .idle }
        XCTAssertEqual(controller.inputButton, controller.model.sendCommand.map(PaletteActions.InputButton.startChat))
    }

    func testTheHintHidesOnlyWhileAriaTypesIntoTheField() async throws {
        let controller = palette(record: { _, _ in Self.heard })
        let host = NSHostingView(rootView: PaletteSearchField(controller: controller, placeholder: "Search"))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 300, height: 40), styleMask: .borderless,
            backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        let field = try XCTUnwrap(host.firstDescendant(FocusingTextField.self))
        field.restoreFocus()
        XCTAssertNotNil(field.currentEditor())
        for end in [Aria_Daemon_V1_DictationStage.delivered, .failed, .cancelled, nil] {
            controller.dictation.apply(Self.typed, typesHere: true)
            try await waitForViews { field.placeholderAttributedString == nil }
            controller.dictation.apply(StatusEvents.dictation(.segmentDelivered), typesHere: true)
            controller.dictation.apply(StatusEvents.dictation(.transcribing), typesHere: true)
            XCTAssertEqual(controller.dictation.phase, .transcribing(9, by: .daemon))
            XCTAssertNil(field.placeholderAttributedString)
            controller.dictation.apply(end.map { StatusEvents.dictation($0) }, typesHere: true)
            try await waitForViews { field.placeholderAttributedString?.string == "Search" }
        }
    }

    func testAnUnavailableMicReportsFailureAndLetsTheUserTryAgain() async throws {
        var attempts = 0
        let controller = palette(record: { _, _ in
            attempts += 1
            if attempts == 1 { throw DaemonFailure.refused(.permissionDenied) }
            return Self.heard
        })
        controller.toggleDictation()
        try await waitForViews { controller.dictation.failure != nil }
        XCTAssertTrue(controller.model.query.isEmpty)
        controller.toggleDictation()
        try await waitForViews { controller.model.query == "settings" }
        XCTAssertNil(controller.dictation.failure)
    }
}
