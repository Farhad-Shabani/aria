import XCTest

@testable import Aria

final class ChatClientTests: XCTestCase {
    private func assistant(
        _ id: Aria_Daemon_V1_AssistantId, name: String, status: Aria_Daemon_V1_AssistantStatus = .ready
    ) -> Aria_Daemon_V1_Assistant {
        var assistant = Aria_Daemon_V1_Assistant()
        assistant.id = id
        assistant.name = name
        assistant.status = status
        return assistant
    }

    func testAssistantsKeepTheDaemonsOrderAndFix() throws {
        var codex = assistant(.codex, name: "Codex", status: .notInstalled)
        codex.fix = "install it"
        let assistants = try ChatClient.assistants(from: [codex, assistant(.claudeCode, name: "Claude")])
        XCTAssertEqual(
            assistants,
            [
                Assistant(id: .codex, name: "Codex", status: .notInstalled, fix: "install it"),
                Assistant(id: .claudeCode, name: "Claude", status: .ready),
            ])
    }

    func testThePickerRequestsAntigravityAndAcceptsAnOlderDaemonsShorterList() throws {
        let supported = ChatClient.listAssistantsRequest.supportedIds
        XCTAssertTrue(supported.contains(.antigravity))
        XCTAssertFalse(supported.contains(.unspecified))
        let older = [assistant(.claudeCode, name: "Claude Code"), assistant(.codex, name: "Codex")]
        let current = older + [assistant(.antigravity, name: "Antigravity")]
        XCTAssertEqual(try ChatClient.assistants(from: older).map(\.id), [.claudeCode, .codex])
        XCTAssertEqual(try ChatClient.assistants(from: current).map(\.id), [.claudeCode, .codex, .antigravity])
    }

    func testTheLocalAssistantsStatusesComeThrough() throws {
        let statuses: [(Aria_Daemon_V1_AssistantStatus, Assistant.Status)] = [
            (.notConfigured, .notConfigured), (.unreachable, .unreachable), (.modelMissing, .modelMissing),
            (.modelUnset, .modelUnset),
        ]
        for (wire, status) in statuses {
            var local = assistant(.localModel, name: "Local Provider", status: wire)
            local.needsModel = true
            let assistants = try ChatClient.assistants(from: [local])
            XCTAssertEqual(
                assistants, [Assistant(id: .localModel, name: "Local Provider", status: status, needsModel: true)])
        }
    }

    private func codexApp() -> Aria_Daemon_V1_AssistantCommandLineApp {
        .with {
            $0.installURL = "https://learn.chatgpt.com/docs/codex/cli"
            $0.signInMethods = [.browser, .deviceCode]
            $0.browser = .client
            $0.exclusive = true
            $0.permission =
                "turn on device code sign-in in your ChatGPT security settings, or ask your workspace administrator"
            $0.terminal = .with {
                $0.command = "codex login"
                $0.replaces = true
            }
            $0.statusCommand = "codex login status"
        }
    }

    func testAnAssistantsKindComesThroughAndAnOlderDaemonsAssistantHasNone() throws {
        var codex = assistant(.codex, name: "Codex")
        codex.commandLineApp = codexApp()
        codex.commandLineApp.signInMethods += [.unspecified, .UNRECOGNIZED(9)]
        var local = assistant(.localModel, name: "Local Provider")
        local.modelServer.setupURL = "https://docs.ariavoice.dev/user-guide/chat.html#use-a-local-model"
        let assistants = try ChatClient.assistants(from: [codex, local, assistant(.claudeCode, name: "Claude Code")])
        let guide = URL(string: "https://docs.ariavoice.dev/user-guide/chat.html#use-a-local-model")
        XCTAssertEqual(
            assistants.map(\.kind), [.commandLineApp(.codex), .modelServer(.init(setupURL: guide)), nil])

        codex.commandLineApp.installURL = ""
        codex.commandLineApp.clearPermission()
        let bare = try ChatClient.assistants(from: [codex]).first?.commandLineApp
        XCTAssertNil(bare?.installURL)
        XCTAssertNil(bare?.permission)
        local.modelServer.setupURL = ""
        XCTAssertNil(try ChatClient.assistants(from: [local]).first?.modelServer?.setupURL)
    }

    func testASetupPageSettingsCantOpenSafelyIsInvalid() {
        var local = assistant(.localModel, name: "Local Provider")
        local.modelServer.setupURL = "http://docs.ariavoice.dev/user-guide/"
        XCTAssertThrowsError(try ChatClient.assistants(from: [local])) {
            XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
        }
    }

    func testAFoundServerNeedsALoopbackEndpoint() throws {
        let found = try FoundModelServer(
            .with {
                $0.endpoint = "http://127.0.0.1:11434/v1/chat/completions"
                $0.modelCount = 3
            })
        XCTAssertEqual(
            found, FoundModelServer(endpoint: "http://127.0.0.1:11434/v1/chat/completions", port: 11434, modelCount: 3))
        XCTAssertThrowsError(
            try FoundModelServer(.with { $0.endpoint = "http://192.168.0.1:11434/v1/chat/completions" }))
    }

    func testTextThatWouldRenderAsMarkdownInANoticeIsInvalid() {
        let link = "[x](y://z)"
        let edits: [(inout Aria_Daemon_V1_Assistant) -> Void] = [
            { $0.name = link },
            { $0.commandLineApp.permission = link },
            { $0.commandLineApp.permission = "ask your\nadministrator" },
            { $0.commandLineApp.permission = String(repeating: "x", count: 301) },
        ]
        for edit in edits {
            var codex = assistant(.codex, name: "Codex")
            codex.commandLineApp = codexApp()
            edit(&codex)
            XCTAssertThrowsError(try ChatClient.assistants(from: [codex]), "\(codex)") {
                XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
            }
        }
    }

    func testAnInstallPageSettingsCantOpenSafelyOrACommandThatBreaksItsCodeSpanIsInvalid() {
        let edits: [(inout Aria_Daemon_V1_AssistantCommandLineApp) -> Void] = [
            { $0.installURL = "http://developers.openai.com/codex/cli" },
            { $0.installURL = "https://" },
            { $0.installURL = "https://exa mple.com/a b" },
            { $0.browser = .unspecified },
            { $0.terminal.command = "codex `login`" },
            { $0.statusCommand = "codex login\nstatus" },
            { $0.terminal.command = String(repeating: "x", count: 201) },
        ]
        for edit in edits {
            var codex = assistant(.codex, name: "Codex")
            codex.commandLineApp = codexApp()
            edit(&codex.commandLineApp)
            XCTAssertThrowsError(try ChatClient.assistants(from: [codex]), "\(codex.commandLineApp)") {
                XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
            }
        }
    }

    func testAnEmptyDuplicateUnknownUnnamedOrStatuslessListIsInvalid() {
        let codex = assistant(.codex, name: "Codex")
        for wire in [
            [], [codex, codex], [assistant(.unspecified, name: "Unknown")],
            [assistant(.UNRECOGNIZED(99), name: "Unknown")], [assistant(.codex, name: " ")],
            [assistant(.codex, name: "Codex", status: .unspecified)],
            [assistant(.codex, name: String(repeating: "x", count: 201))],
            [assistant(.codex, name: "Co\u{07}dex")],
        ] {
            XCTAssertThrowsError(try ChatClient.assistants(from: wire)) {
                XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
            }
        }
    }

    func testTextFitsDeliveryUpToTheDaemonsLimitInBytes() {
        let limit = 64 * 1024
        XCTAssertTrue(ChatClient.fitsDelivery(String(repeating: "a", count: limit)))
        XCTAssertFalse(ChatClient.fitsDelivery(String(repeating: "a", count: limit + 1)))
        XCTAssertFalse(ChatClient.fitsDelivery(String(repeating: "é", count: limit / 2 + 1)))
    }

    func testAPromptRunOnAnEntryNamesItAndNoAppOrOutputMode() {
        let request = ChatClient.replyRequest(entry: 7, source: .stored(id: "summarize"))

        XCTAssertEqual(request.historyEntryID, 7)
        XCTAssertEqual(request.promptID, "summarize")
        XCTAssertFalse(request.hasOutputMode)
        XCTAssertTrue(request.applicationID.isEmpty)
    }

    func testAOneOffRunSendsItsInstructionsInPlaceOfAPrompt() {
        let request = ChatClient.replyRequest(entry: 7, source: .oneOff(instructions: "List the action items."))

        XCTAssertEqual(request.prompt, .instructions("List the action items."))
    }

    func testChatSkillsBelongToTheAssistantThatListedThem() throws {
        let longest = String(repeating: "z", count: 64)
        var response = Aria_Daemon_V1_ListChatSkillsResponse()
        response.assistantID = .localModel
        XCTAssertEqual(try ChatClient.chatSkills(from: response), [])

        response.assistantID = .antigravity
        response.names = ["review-2_notes", longest]
        XCTAssertEqual(
            try ChatClient.chatSkills(from: response),
            [
                .skill(name: "review-2_notes", assistantID: .antigravity),
                .skill(name: longest, assistantID: .antigravity),
            ])
    }

    func testChatSkillsRejectInvalidSourcesNamesAndOrdering() {
        let invalid: [(Aria_Daemon_V1_AssistantId, [String])] = [
            (.unspecified, []), (.UNRECOGNIZED(99), ["review"]), (.localModel, ["review"]),
            (.codex, [""]), (.codex, ["review", "review"]), (.codex, ["review", "edit"]),
            (.codex, ["../private"]), (.codex, ["edit\nnotes"]), (.codex, ["Review"]), (.codex, ["café"]),
            (.codex, [String(repeating: "x", count: 65)]), (.codex, (100...356).map { String($0) }),
        ]
        for (assistant, names) in invalid {
            let response = Aria_Daemon_V1_ListChatSkillsResponse.with {
                $0.assistantID = assistant
                $0.names = names
            }
            XCTAssertThrowsError(try ChatClient.chatSkills(from: response)) {
                XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
            }
        }
    }

    func testAGuidedQuestionSendsOnlyThePromptIDOrSkillNameOutsideTheText() {
        let target = ChatTarget(workdir: "/code/aria", assistantID: .codex)
        let guides: [(ChatGuide, Aria_Daemon_V1_GuidedChat.OneOf_Guide)] = [
            (.prompt(id: "edit", name: "Review"), .promptID("edit")),
            (.skill(name: "review", assistantID: .codex), .skill("review")),
        ]
        for (guide, expected) in guides {
            let request = ChatClient.startRequest(
                text: "Check the launch notes.", context: .guide(guide), at: target, ownVoice: false,
                tapCancels: false)
            XCTAssertFalse(request.tapCancels)
            XCTAssertEqual(request.text, "Check the launch notes.")
            XCTAssertEqual(request.assistantID, .codex)
            XCTAssertEqual(
                request.chat,
                .guided(
                    .with {
                        $0.workdir = "/code/aria"
                        $0.guide = expected
                    }))
            XCTAssertFalse(request.hasOutputMode)
        }
    }

    func testANewChatAsksTheDaemonToNameItInTheFolderInFront() {
        let request = ChatClient.startRequest(
            text: "When is lunch?", context: nil, at: ChatTarget(workdir: "/code/aria", assistantID: .codex),
            ownVoice: true, tapCancels: true)

        XCTAssertEqual(request.text, "When is lunch?")
        XCTAssertEqual(request.assistantID, .codex)
        XCTAssertEqual(request.chat, .start(.with { $0.workdir = "/code/aria" }))
        XCTAssertTrue(request.ownVoice)
        XCTAssertTrue(request.tapCancels)
        XCTAssertFalse(request.hasOutputMode, "nothing is typed into the app in front")
        let quoting = ChatClient.startRequest(
            text: "Make it shorter", context: .quote(text: "Launch notes", entry: 2),
            at: ChatTarget(workdir: "/code/aria", assistantID: .codex), ownVoice: false, tapCancels: false)
        XCTAssertEqual(
            quoting.start,
            .with {
                $0.workdir = "/code/aria"
                $0.quote = "Launch notes"
                $0.quotedEntryID = 2
            }, "a chat started from a text sends it, and where it comes from")
    }

    func testANewChatTakesItsKeyFromTheReply() throws {
        let response = Aria_Daemon_V1_AskResponse.with {
            $0.ticket = 7
            $0.chat = .with {
                $0.assistantID = .codex
                $0.name = "c1"
            }
        }

        XCTAssertEqual(
            try ChatClient.started(response),
            StartedChat(ticket: 7, chat: ChatKey(assistantID: .codex, name: "c1")))
    }

    func testAReplyThatNamesNoChatIsInvalid() {
        let unnamed = Aria_Daemon_V1_AskResponse.with {
            $0.ticket = 7
            $0.chat = .with { $0.assistantID = .codex }
        }
        for response in [Aria_Daemon_V1_AskResponse.with { $0.ticket = 7 }, unnamed] {
            XCTAssertThrowsError(try ChatClient.started(response)) {
                XCTAssertEqual($0 as? DaemonFailure, .invalidResponse)
            }
        }
    }

    func testAFollowUpSendsItsChatAndKnownFolderButNoOutputMode() {
        let key = ChatKey(assistantID: .codex, name: "c1")
        let request = ChatClient.askRequest(
            text: "When is lunch?", in: key, folder: "/code/aria", ownVoice: true, tapCancels: false)

        XCTAssertEqual(request.text, "When is lunch?")
        XCTAssertEqual(request.assistantID, .codex)
        XCTAssertEqual(
            request.chat,
            .named(
                .with {
                    $0.name = "c1"
                    $0.workdir = "/code/aria"
                }),
            "the folder seeds a chat whose folder record the daemon lost")
        XCTAssertEqual(
            ChatClient.askRequest(text: "When is lunch?", in: key, folder: nil, ownVoice: true, tapCancels: false)
                .chat,
            .named(.with { $0.name = "c1" }), "an unknown folder seeds nothing")
        XCTAssertTrue(request.ownVoice)
        XCTAssertFalse(request.tapCancels)
        XCTAssertFalse(request.hasOutputMode, "nothing is typed into the app in front")
    }
}
