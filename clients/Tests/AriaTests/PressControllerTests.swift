import XCTest

@testable import Aria

@MainActor
final class PressControllerTests: XCTestCase {
    private static let key = ChatKey(assistantID: .claudeCode, name: "c1")
    private static let minted = ChatKey(assistantID: .claudeCode, name: "minted")
    private static let chat = ChatTarget(workdir: "/code/aria", assistantID: .claudeCode)

    private static func chatEffects(refusing failure: DaemonFailure? = nil) -> Chats.Effects {
        .init(
            resolve: { Self.chat },
            start: { _, _, _, _ in
                if let failure { throw failure }
                return StartedChat(ticket: 7, chat: minted)
            },
            ask: { _, _, _, _, _ in
                if let failure { throw failure }
                return 7
            },
            cancel: { _ in },
            read: { _, _ in ChatPage(asks: [], older: nil) },
            pending: { _ in [] })
    }

    private static func effects(
        hearing heard: String? = nil, during: @escaping @MainActor () -> Void = {},
        promptFailing failure: DaemonFailure = .refused(.promptMissing),
        folders: @escaping @MainActor (String?) -> Void = { _ in }
    ) -> PressController.Effects {
        .init(
            transcribe: { folder, opened in
                opened(5)
                folders(folder)
                during()
                return heard.map { Self.result($0) } ?? .stopAccepted
            },
            runPrompt: { _, _, _ in throw failure })
    }

    private static func result(
        _ text: String, issue: Aria_Daemon_V1_RecordingIssue = .unspecified
    ) -> DictationClient.Outcome {
        let result = Aria_Daemon_V1_DictationResult.with {
            $0.text = text
            $0.ownVoice = true
            $0.recordingIssue = issue
        }
        return DictationClient.Outcome(result)
    }

    private func waitUntil(_ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<200 where !condition() { await Task.yield() }
        XCTAssertTrue(condition(), file: file, line: line)
    }

    func testAPalettePromptKeepsTheAppThatOpenedThePalette() async {
        var destination: String?
        var runs: [RunID] = []
        var effects = Self.effects(hearing: "tidy this up")
        effects.runPrompt = { _, _, application in
            destination = application
            return 7
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(
                id: "polish", canRun: { true }, started: { runs.append($0) }, refused: { _, _ in XCTFail() }),
            effects: effects)
        controller.press(in: "com.example.editor")
        await waitUntil { destination != nil }
        XCTAssertEqual(destination, "com.example.editor")
        XCTAssertEqual(runs, [.recording(5), .ticket(7)])
    }

    func testAPromptRunTheDaemonTurnsDownIsReportedWithItsRecording() async {
        var refusals: [PressController.PromptFailure] = []
        var runs: [RunID?] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(
                id: "polish", canRun: { true }, started: { _ in },
                refused: {
                    runs.append($0)
                    refusals.append($1)
                }),
            effects: Self.effects(hearing: "tidy this up", promptFailing: .refused(.promptMissing)))

        controller.press()

        await waitUntil { !refusals.isEmpty && !controller.isBusy }
        XCTAssertEqual(refusals, [.daemon(.refused(.promptMissing))])
        XCTAssertEqual(runs, [.recording(5)])
    }

    func testAPromptRunThatMayStillStartIsNotReported() async {
        var refusals = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(id: "polish", canRun: { true }, started: { _ in }, refused: { _, _ in refusals += 1 }),
            effects: Self.effects(hearing: "tidy this up", promptFailing: .timeout))

        controller.press()

        await waitUntil { !controller.isBusy }
        XCTAssertEqual(refusals, 0, "a timed-out call may still have started the run")
    }

    func testAnIncompletePromptRunsNothingAndReleasesTheNextPress() async {
        let status = StatusHarness()
        var submitted: [String] = []
        var runs: [RunID] = []
        var result = Self.result("send", issue: .truncated)
        var effects = Self.effects()
        effects.transcribe = { _, opened in
            opened(5)
            return result
        }
        effects.runPrompt = { text, _, _ in
            submitted.append(text)
            return 7
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(
                id: "polish", canRun: { true }, started: { runs.append($0) },
                refused: { status.refusals.send(.init(prompt: "Polish", recording: $0, failure: $1)) }),
            effects: effects)

        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(runs, [.recording(5)])
        XCTAssertTrue(submitted.isEmpty)
        XCTAssertEqual(status.shown?.label, "Polish · not sent · incomplete recording")
        XCTAssertEqual(status.announcements.count, 1)

        result = Self.result("don’t send")
        controller.press()
        await waitUntil { runs.last == .ticket(7) }
        XCTAssertEqual(submitted, ["don’t send"])
    }

    func testAnIncompleteAskSendsNothingEvenWithoutProgressAndAllowsAnotherQuestion() async {
        for target in [AskTarget.new, .followUp(Self.key)] {
            var submitted: [String] = []
            var chatEffects = Self.chatEffects()
            chatEffects.start = { question, _, _, _ in
                submitted.append(question)
                return StartedChat(ticket: 7, chat: Self.minted)
            }
            chatEffects.ask = { question, _, _, _, _ in
                submitted.append(question)
                return 7
            }
            let chats = Chats(effects: chatEffects)
            if case .followUp(let key) = target { chats.open(key, folder: nil) }
            let status = StatusHarness()
            var shown = 0
            var result = DictationClient.Outcome.stopAccepted
            var effects = Self.effects()
            effects.transcribe = { _, _ in result }
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(
                    chats, target: { target }, show: { shown += 1 }, feedback: status.controller.askFeedback),
                effects: effects)

            for issue: Aria_Daemon_V1_RecordingIssue in [.gap, .UNRECOGNIZED(42)] {
                result = Self.result("send", issue: issue)
                controller.press()
                await waitUntil { !controller.isBusy }
                XCTAssertEqual(shown, 0)
                XCTAssertTrue(submitted.isEmpty)
                XCTAssertTrue(chats.shown?.asks.isEmpty ?? true)
                if case .followUp = target { XCTAssertTrue(chats.takesFollowUp) }
                XCTAssertEqual(status.shown?.label, "not sent · incomplete recording")
                XCTAssertEqual(status.controller.askFailure, .incompleteRecording)
                XCTAssertEqual(status.announcements.last, AskStartFailure.incompleteRecording.message)
            }

            result = Self.result("don’t send")
            controller.press()
            await waitUntil { !submitted.isEmpty }
            XCTAssertEqual(submitted, ["don’t send"])
            XCTAssertEqual(shown, 1)
            XCTAssertNil(status.controller.askFailure)
        }
    }

    func testAnAskPressWithNowhereToAskRecordsNothing() {
        var folders: [String?] = []
        var feedback: [PressController.AskFeedback] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Chats(effects: Self.chatEffects()), target: { nil }, show: { XCTFail("nothing shows") },
                feedback: { feedback.append($0) }),
            effects: Self.effects(hearing: "When is lunch?", folders: { folders.append($0) }))

        controller.press()

        XCTAssertFalse(controller.isBusy, "no recording starts")
        XCTAssertEqual(folders, [])
        XCTAssertEqual(feedback, [.failed(.refused(.busy))])
    }

    func testAskPreparesImmediatelyIgnoresRepeatsAndRecoversFromResolveFailure() async {
        var feedback: [PressController.AskFeedback] = []
        var isAvailable = false
        var chatEffects = Self.chatEffects()
        chatEffects.resolve = {
            guard isAvailable else { throw DaemonFailure.refused(.invalidRequest) }
            return Self.chat
        }
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Chats(effects: chatEffects), target: { feedback.last == .preparing ? nil : .new }, show: { shown += 1 },
                feedback: { feedback.append($0) }),
            effects: Self.effects(hearing: "When is lunch?"))

        controller.press()
        controller.press()
        XCTAssertEqual(feedback, [.preparing])
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.refused(.invalidRequest))])
        XCTAssertEqual(shown, 0)

        isAvailable = true
        feedback.removeAll()
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .recording(5), .ended])
        XCTAssertEqual(shown, 1)
    }

    func testFollowUpReportsRecordingStartupFailureAndReleasesChat() async {
        let chats = Chats(effects: Self.chatEffects())
        chats.open(Self.key, folder: nil)
        var feedback: [PressController.AskFeedback] = []
        var effects = Self.effects()
        effects.transcribe = { _, _ in throw DaemonFailure.unavailable }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { .followUp(Self.key) }, show: { XCTFail("nothing shows") },
                feedback: { feedback.append($0) }),
            effects: effects)

        controller.press()

        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.unavailable)])
        XCTAssertTrue(chats.takesFollowUp)
    }

    func testAskEndsPreparationOnStopCancellationOrSilenceWithoutARecording() async {
        let failures: [DaemonFailure?] = [nil, .cancelled, .refused(.cancelled), .refused(.noSpeech)]
        for failure in failures {
            var feedback: [PressController.AskFeedback] = []
            var effects = Self.effects()
            effects.transcribe = { _, _ in
                if let failure { throw failure }
                return .stopAccepted
            }
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(
                    Chats(effects: Self.chatEffects()), target: { .new }, show: { XCTFail("nothing shows") },
                    feedback: { feedback.append($0) }),
                effects: effects)

            controller.press()

            await waitUntil { !controller.isBusy }
            XCTAssertEqual(feedback, [.preparing, .ended])
        }
    }

    func testAskReportsCaptureFailureEvenAfterTheDaemonNamesTheRecording() async {
        var feedback: [PressController.AskFeedback] = []
        var effects = Self.effects()
        var opensRecording = true
        effects.transcribe = { _, opened in
            if opensRecording { opened(5) }
            throw DaemonFailure.refused(.captureFailed)
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Chats(effects: Self.chatEffects()), target: { .new }, show: { XCTFail("nothing shows") },
                feedback: { feedback.append($0) }),
            effects: effects)

        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .recording(5), .failed(.refused(.captureFailed))])

        opensRecording = false
        feedback.removeAll()
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.refused(.captureFailed))])
    }

    func testSpokenQuestionsReportRefusalBeforeATicketArrives() async {
        for target in [AskTarget.new, .followUp(Self.key)] {
            let chats = Chats(effects: Self.chatEffects(refusing: .refused(.invalidRequest)))
            let status = StatusHarness()
            var isShown = false
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(
                    chats, target: { target }, show: { isShown = true }, feedback: status.controller.askFeedback),
                effects: Self.effects(hearing: "When is lunch?"))

            controller.press()
            await waitUntil { status.controller.askFailure != nil }

            XCTAssertTrue(isShown)
            XCTAssertEqual(chats.shown?.asks.first?.question, "When is lunch?")
            XCTAssertEqual(status.shown?.label, "chat folder unavailable")
            XCTAssertEqual(status.controller.askFailure?.opensSettingsFile, true)
            XCTAssertEqual(status.announcements.count, 1)
            XCTAssertNil(chats.shown?.asks.first?.state.announcement)
        }
    }

    func testASecondAskCanRecordWhileTheFirstWaitsForItsTicket() async throws {
        var first: CheckedContinuation<StartedChat, Error>?
        var chatEffects = Self.chatEffects()
        chatEffects.start = { _, _, _, _ in try await withCheckedThrowingContinuation { first = $0 } }
        chatEffects.ask = { _, _, _, _, _ in
            XCTFail()
            return 0
        }
        chatEffects.cancel = { _ in XCTFail() }
        let chats = Chats(effects: chatEffects)
        let status = StatusHarness()
        var next: CheckedContinuation<DictationClient.Outcome, Never>?
        var recordings = 0
        var effects = Self.effects()
        effects.transcribe = { _, opened in
            recordings += 1
            opened(5)
            if recordings == 1 { return Self.result("Lunch?") }
            return await withCheckedContinuation { next = $0 }
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { AskTarget(shown: chats.shown) }, show: {},
                feedback: status.controller.askFeedback),
            effects: effects)

        controller.press()
        await waitUntil { first != nil }
        XCTAssertFalse(controller.isBusy)
        XCTAssertNil(status.shown)
        chats.close()
        controller.press()
        await waitUntil { next != nil }
        try XCTUnwrap(first).resume(throwing: DaemonFailure.refused(.invalidRequest))
        await waitUntil { chats.followed.isEmpty }
        XCTAssertEqual(status.shown?.state.isRecording, true)
        XCTAssertNil(status.controller.askFailure)
        XCTAssertTrue(status.announcements.isEmpty)
        XCTAssertNil(chats.lastOutcome)
        try XCTUnwrap(next).resume(returning: .stopAccepted)
        await waitUntil { !controller.isBusy }
    }

    func testUnconfirmedSubmissionNeverSuggestsRepeatingTheQuestion() async throws {
        for failure in [DaemonFailure.timeout, .invalidResponse, .other] {
            let status = StatusHarness()
            let chats = Chats(effects: Self.chatEffects(refusing: failure))
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(chats, target: { .new }, show: {}, feedback: status.controller.askFeedback),
                effects: Self.effects(hearing: "Lunch?"))
            controller.press()
            await waitUntil { status.controller.askFailure != nil }
            let notice = try XCTUnwrap(status.controller.askFailure)
            XCTAssertEqual(status.shown?.label, "check chat")
            XCTAssertEqual(status.shown?.state.tint, OverlayStyle.ink)
            XCTAssertEqual(status.announcements, [notice.message])
            XCTAssertEqual(chats.shown?.asks.last?.state, .failed(notice.message, announce: false))
            XCTAssertFalse(notice.message.contains("again"))
        }
    }

    func testTranscriptionFailureOffersSpeechModelGuidance() async throws {
        let status = StatusHarness()
        var effects = Self.effects()
        effects.transcribe = { _, opened in
            opened(5)
            throw DaemonFailure.refused(.transcriptionFailed)
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Chats(effects: Self.chatEffects()), target: { .new }, show: { XCTFail() },
                feedback: status.controller.askFeedback),
            effects: effects)
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(status.shown?.label, "couldn’t transcribe")
        let notice = try XCTUnwrap(status.controller.askFailure)
        XCTAssertTrue(notice.message.contains("speech model"))
        XCTAssertEqual(status.announcements, [notice.message])
    }

    func testAFollowUpAsksInItsChatAndFreesTheNextPress() async {
        let chats = Chats(effects: Self.chatEffects())
        chats.open(Self.key, folder: "/code/aria")
        var tookFollowUpWhileRecording: Bool?
        var folders: [String?] = []
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { .followUp(Self.key) }, show: { shown += 1 }, feedback: { _ in }),
            effects: Self.effects(
                hearing: "And dinner?",
                during: {
                    tookFollowUpWhileRecording = chats.takesFollowUp || chats.send("Typed")
                },
                folders: { folders.append($0) }))

        controller.press()

        await waitUntil { shown == 1 && !controller.isBusy }
        XCTAssertEqual(tookFollowUpWhileRecording, false, "nothing is typed in while it is recorded")
        XCTAssertEqual(chats.shown?.key, Self.key)
        XCTAssertEqual(chats.shown?.asks.map(\.question), ["And dinner?"])
        XCTAssertEqual(folders, ["/code/aria"])
        controller.press()
        await waitUntil { folders.count == 2 }
    }

    func testAFollowUpGoesToTheChatsNewNameWhenRenamedWhileRecorded() async {
        var askedIn: [ChatKey] = []
        var chatEffects = Self.chatEffects()
        chatEffects.ask = { _, chat, _, _, _ in
            askedIn.append(chat)
            return 7
        }
        let chats = Chats(effects: chatEffects)
        chats.open(Self.key, folder: "/code/aria")
        let renamed = ChatKey(assistantID: .claudeCode, name: "Lunch plans")
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(chats, target: { .followUp(Self.key) }, show: { shown += 1 }, feedback: { _ in }),
            effects: Self.effects(hearing: "And dinner?", during: { chats.renamed(Self.key, to: renamed) }))

        controller.press()

        await waitUntil { shown == 1 && askedIn.count == 1 }
        XCTAssertEqual(askedIn, [renamed])
        XCTAssertEqual(chats.shown?.key, renamed)
    }

    func testANewAskStartsAChatInTheFolderInFrontAndFreesTheNextPress() async {
        let chats = Chats(effects: Self.chatEffects())
        var folders: [String?] = []
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(chats, target: { .new }, show: { shown += 1 }, feedback: { _ in }),
            effects: Self.effects(hearing: "When is lunch?", folders: { folders.append($0) }))

        controller.press()

        await waitUntil { shown == 1 && !controller.isBusy }
        await waitUntil { chats.shown?.key == Self.minted }
        XCTAssertEqual(chats.shown?.folder, "/code/aria")
        XCTAssertEqual(chats.shown?.asks.map(\.question), ["When is lunch?"])
        XCTAssertEqual(folders, ["/code/aria"])
        controller.press()
        await waitUntil { folders.count == 2 }
    }

    func testSilenceOpensNothingAndFreesTheNextPress() async {
        let chats = Chats(effects: Self.chatEffects())
        var folders: [String?] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { .followUp(Self.key) },
                show: { XCTFail("nothing shows") }, feedback: { _ in }),
            effects: Self.effects(hearing: nil, folders: { folders.append($0) }))

        controller.press()

        await waitUntil { folders.count == 1 && !controller.isBusy }
        XCTAssertNil(chats.shown)
        chats.open(Self.key, folder: nil)
        XCTAssertTrue(chats.takesFollowUp)
    }
}
