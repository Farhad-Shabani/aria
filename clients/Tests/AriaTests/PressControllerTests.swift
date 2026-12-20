import XCTest

@testable import Aria

@MainActor
final class PressControllerTests: XCTestCase {
    private static let key = ChatKey(assistantID: .claudeCode, name: "c1")
    private static let minted = ChatKey(assistantID: .claudeCode, name: "minted")
    private static let chat = ChatTarget(workdir: "/code/aria", assistantID: .claudeCode)

    private static func chats(refusing failure: DaemonFailure? = nil) -> Chats {
        Chats(
            effects: .init(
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
                pending: { _ in [] }))
    }

    private static func effects(
        hearing heard: String?, during: @escaping @MainActor () -> Void = {},
        promptFailing failure: DaemonFailure = .refused(.promptMissing),
        folders: @escaping @MainActor (String?) -> Void
    ) -> PressController.Effects {
        .init(
            transcribe: { folder, opened in
                opened(5)
                folders(folder)
                during()
                return heard.map { DictationClient.Transcript(text: $0, ownVoice: true) }
            },
            resolve: { chat },
            runPrompt: { _, _, _ in throw failure })
    }

    private func waitUntil(_ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) async {
        for _ in 0..<200 where !condition() { await Task.yield() }
        XCTAssertTrue(condition(), file: file, line: line)
    }

    func testAPalettePromptKeepsTheAppThatOpenedThePalette() async {
        var destination: String?
        var effects = Self.effects(hearing: "tidy this up") { _ in }
        effects.runPrompt = { _, _, application in
            destination = application
            return 7
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(id: "polish", canRun: { true }, refused: { _, _ in XCTFail() }),
            effects: effects)
        controller.press(in: "com.example.editor")
        await waitUntil { destination != nil }
        XCTAssertEqual(destination, "com.example.editor")
    }

    func testAPromptRunTheDaemonTurnsDownIsReportedWithItsRecording() async {
        var refusals: [DaemonFailure] = []
        var runs: [RunID?] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(
                id: "polish", canRun: { true },
                refused: {
                    runs.append($0)
                    refusals.append($1)
                }),
            effects: Self.effects(hearing: "tidy this up", promptFailing: .refused(.promptMissing)) { _ in })

        controller.press()

        await waitUntil { !refusals.isEmpty && !controller.isBusy }
        XCTAssertEqual(refusals, [.refused(.promptMissing)])
        XCTAssertEqual(runs, [.recording(5)])
    }

    func testAPromptRunThatMayStillStartIsNotReported() async {
        var refusals = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .prompt(id: "polish", canRun: { true }, refused: { _, _ in refusals += 1 }),
            effects: Self.effects(hearing: "tidy this up", promptFailing: .timeout) { _ in })

        controller.press()

        await waitUntil { !controller.isBusy }
        XCTAssertEqual(refusals, 0, "a timed-out call may still have started the run")
    }

    func testAnAskPressWithNowhereToAskRecordsNothing() {
        var folders: [String?] = []
        var feedback: [PressController.AskFeedback] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Self.chats(), target: { nil }, show: { XCTFail("nothing shows") },
                feedback: { feedback.append($0) }),
            effects: Self.effects(hearing: "When is lunch?") { folders.append($0) })

        controller.press()

        XCTAssertFalse(controller.isBusy, "no recording starts")
        XCTAssertEqual(folders, [])
        XCTAssertEqual(feedback, [.failed(.refused(.busy))])
    }

    func testAskPreparesImmediatelyIgnoresRepeatsAndRecoversFromResolveFailure() async {
        var feedback: [PressController.AskFeedback] = []
        var started: [RunID] = []
        var available = false
        var effects = Self.effects(hearing: "When is lunch?") { _ in }
        effects.resolve = {
            guard available else { throw DaemonFailure.refused(.invalidRequest) }
            return Self.chat
        }
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Self.chats(), target: { feedback.last == .preparing ? nil : .new }, show: { shown += 1 },
                feedback: { feedback.append($0) }),
            effects: effects,
            started: {
                XCTAssertEqual(feedback, [.preparing])
                started.append($0)
            })

        controller.press()
        controller.press()
        XCTAssertEqual(feedback, [.preparing])
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.refused(.invalidRequest))])
        XCTAssertEqual(started, [])
        XCTAssertEqual(shown, 0)

        available = true
        feedback.removeAll()
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .ended])
        XCTAssertEqual(started, [.recording(5)])
        XCTAssertEqual(shown, 1)
    }

    func testFollowUpReportsRecordingStartupFailureAndReleasesChat() async {
        let chats = Self.chats()
        var feedback: [PressController.AskFeedback] = []
        var effects = Self.effects(hearing: nil) { _ in }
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
        XCTAssertNil(chats.recording)
    }

    func testAskEndsPreparationOnStopCancellationOrSilenceWithoutARecording() async {
        let failures: [DaemonFailure?] = [nil, .cancelled, .refused(.cancelled), .refused(.noSpeech)]
        for failure in failures {
            var feedback: [PressController.AskFeedback] = []
            var effects = Self.effects(hearing: nil) { _ in }
            effects.transcribe = { _, _ in
                if let failure { throw failure }
                return nil
            }
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(
                    Self.chats(), target: { .new }, show: { XCTFail("nothing shows") },
                    feedback: { feedback.append($0) }),
                effects: effects,
                started: { _ in XCTFail("no recording opened") })

            controller.press()

            await waitUntil { !controller.isBusy }
            XCTAssertEqual(feedback, [.preparing, .ended])
        }
    }

    func testAskReportsCaptureFailureEvenAfterTheDaemonNamesTheRecording() async {
        var feedback: [PressController.AskFeedback] = []
        var effects = Self.effects(hearing: nil) { _ in }
        var opens = true
        effects.transcribe = { _, opened in
            if opens { opened(5) }
            throw DaemonFailure.refused(.captureFailed)
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Self.chats(), target: { .new }, show: { XCTFail("nothing shows") },
                feedback: { feedback.append($0) }),
            effects: effects)

        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.refused(.captureFailed))])

        opens = false
        feedback.removeAll()
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(feedback, [.preparing, .failed(.refused(.captureFailed))])
    }

    func testSpokenQuestionsReportRefusalBeforeATicketArrives() async {
        for target in [AskTarget.new, .followUp(Self.key)] {
            let chats = Self.chats(refusing: .refused(.invalidRequest))
            let status = StatusHarness()
            var shown = false
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(
                    chats, target: { target }, show: { shown = true }, feedback: status.controller.askFeedback),
                effects: Self.effects(hearing: "When is lunch?") { _ in },
                started: status.controller.noteAsk)

            controller.press()
            await waitUntil { status.controller.askFailure != nil }

            XCTAssertTrue(shown)
            XCTAssertEqual(chats.shown?.asks.first?.question, "When is lunch?")
            XCTAssertEqual(status.shown?.label, "chat folder unavailable")
            XCTAssertEqual(status.controller.askFailure?.opensSettingsFile, true)
            XCTAssertEqual(status.announcements.count, 1)
            XCTAssertNil(chats.shown?.asks.first?.state.announcement)
        }
    }

    func testASecondAskCanRecordWhileTheFirstWaitsForItsTicket() async throws {
        var first: CheckedContinuation<StartedChat, Error>?
        let chats = Chats(
            effects: .init(
                resolve: { Self.chat },
                start: { _, _, _, _ in try await withCheckedThrowingContinuation { first = $0 } },
                ask: { _, _, _, _, _ in
                    XCTFail()
                    return 0
                },
                cancel: { _ in XCTFail() },
                read: { _, _ in ChatPage(asks: [], older: nil) },
                pending: { _ in [] }))
        let status = StatusHarness()
        var next: CheckedContinuation<DictationClient.Transcript?, Never>?
        var recordings = 0
        var effects = Self.effects(hearing: nil) { _ in }
        effects.transcribe = { _, opened in
            recordings += 1
            opened(5)
            if recordings == 1 { return .init(text: "Lunch?", ownVoice: true) }
            return await withCheckedContinuation { next = $0 }
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { AskTarget(shown: chats.shown) }, show: {},
                feedback: status.controller.askFeedback),
            effects: effects, started: status.controller.noteAsk)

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
        try XCTUnwrap(next).resume(returning: nil)
        await waitUntil { !controller.isBusy }
    }

    func testUnconfirmedSubmissionNeverSuggestsRepeatingTheQuestion() async throws {
        for failure in [DaemonFailure.timeout, .invalidResponse, .other] {
            let status = StatusHarness()
            let chats = Self.chats(refusing: failure)
            let controller = PressController(
                events: DaemonEvents(),
                operation: .ask(chats, target: { .new }, show: {}, feedback: status.controller.askFeedback),
                effects: Self.effects(hearing: "Lunch?") { _ in }, started: status.controller.noteAsk)
            controller.press()
            await waitUntil { status.controller.askFailure != nil }
            let notice = try XCTUnwrap(status.controller.askFailure)
            XCTAssertEqual(notice.label, "send unconfirmed")
            XCTAssertEqual(status.announcements, [notice.message])
            XCTAssertEqual(chats.shown?.asks.last?.state, .failed(notice.message, announce: false))
            XCTAssertFalse(notice.message.contains("again"))
        }
    }

    func testTranscriptionFailureOffersSpeechModelGuidance() async throws {
        let status = StatusHarness()
        var effects = Self.effects(hearing: nil) { _ in }
        effects.transcribe = { _, opened in
            opened(5)
            throw DaemonFailure.refused(.transcriptionFailed)
        }
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                Self.chats(), target: { .new }, show: { XCTFail() }, feedback: status.controller.askFeedback),
            effects: effects, started: status.controller.noteAsk)
        controller.press()
        await waitUntil { !controller.isBusy }
        XCTAssertEqual(status.shown?.label, "couldn’t transcribe")
        let notice = try XCTUnwrap(status.controller.askFailure)
        XCTAssertTrue(notice.message.contains("speech model"))
        XCTAssertEqual(status.announcements, [notice.message])
    }

    func testAFollowUpAsksInItsChatAndFreesTheNextPress() async {
        let chats = Self.chats()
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
                }
            ) { folders.append($0) })

        controller.press()

        await waitUntil { shown == 1 && !controller.isBusy }
        XCTAssertEqual(tookFollowUpWhileRecording, false, "nothing is typed in while it is recorded")
        XCTAssertNil(chats.recording)
        XCTAssertEqual(chats.shown?.key, Self.key)
        XCTAssertEqual(chats.shown?.asks.map(\.question), ["And dinner?"])
        XCTAssertEqual(folders, ["/code/aria"])
        controller.press()
        await waitUntil { folders.count == 2 }
    }

    func testAFollowUpGoesToTheChatsNewNameWhenRenamedWhileRecorded() async {
        var askedIn: [ChatKey] = []
        let chats = Chats(
            effects: .init(
                resolve: { Self.chat },
                start: { _, _, _, _ in StartedChat(ticket: 7, chat: Self.minted) },
                ask: { _, chat, _, _, _ in
                    askedIn.append(chat)
                    return 7
                },
                cancel: { _ in },
                read: { _, _ in ChatPage(asks: [], older: nil) },
                pending: { _ in [] }))
        chats.open(Self.key, folder: "/code/aria")
        let renamed = ChatKey(assistantID: .claudeCode, name: "Lunch plans")
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(chats, target: { .followUp(Self.key) }, show: { shown += 1 }, feedback: { _ in }),
            effects: Self.effects(hearing: "And dinner?", during: { chats.renamed(Self.key, to: renamed) }) { _ in })

        controller.press()

        await waitUntil { shown == 1 && askedIn.count == 1 }
        XCTAssertEqual(askedIn, [renamed])
        XCTAssertEqual(chats.shown?.key, renamed)
    }

    func testANewAskStartsAChatInTheFolderInFrontAndFreesTheNextPress() async {
        let chats = Self.chats()
        var folders: [String?] = []
        var shown = 0
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(chats, target: { .new }, show: { shown += 1 }, feedback: { _ in }),
            effects: Self.effects(hearing: "When is lunch?") { folders.append($0) })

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
        let chats = Self.chats()
        var folders: [String?] = []
        let controller = PressController(
            events: DaemonEvents(),
            operation: .ask(
                chats, target: { .followUp(Self.key) },
                show: { XCTFail("nothing shows") }, feedback: { _ in }),
            effects: Self.effects(hearing: nil) { folders.append($0) })

        controller.press()

        await waitUntil { folders.count == 1 && !controller.isBusy }
        XCTAssertNil(chats.recording)
        XCTAssertNil(chats.shown)
    }
}
