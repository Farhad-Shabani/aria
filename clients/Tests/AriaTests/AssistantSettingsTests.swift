import XCTest

@testable import Aria

@MainActor
final class AssistantSettingsTests: XCTestCase {
    func testAnAssistantThatDoesntAnswerAlwaysSaysWhy() {
        for status in Assistant.Status.allCases where !status.answers {
            let assistant = Assistant(id: .localModel, name: "Local Provider", status: status)
            XCTAssertNotNil(assistant.problem, "\(status)")
        }
    }

    func testTryAgainIsOfferedForEveryStatusAnInstallOrRestartCanFix() {
        XCTAssertEqual(Set(Assistant.Status.allCases.filter(\.canTryAgain)), [.notInstalled, .unreachable, .unchecked])
    }

    func testOnlyAnAssistantWithoutADefaultAsksForAModel() {
        XCTAssertEqual(AssistantModelSection.noModelChoice(needsModel: false, modelID: ""), "Default")
        XCTAssertEqual(AssistantModelSection.noModelChoice(needsModel: false, modelID: "gpt"), "Default")
        XCTAssertEqual(AssistantModelSection.noModelChoice(needsModel: true, modelID: ""), "Choose a model")
        XCTAssertNil(AssistantModelSection.noModelChoice(needsModel: true, modelID: "qwen"))
    }

    func testAnUncheckedAssistantGivesTheReasonThenItsAppsReadOnlyStatusCommand() {
        let reason = "Its status check gave an answer Aria doesn’t recognize."
        let claude = Assistant(
            id: .claudeCode, name: "Claude Code", status: .unchecked, fix: reason, kind: .commandLineApp(.claudeCode))
        let codex = Assistant(id: .codex, name: "Codex", status: .unchecked, kind: .commandLineApp(.codex))
        XCTAssertEqual(claude.hint(offersSignIn: true), reason + " To check it in Terminal, run `claude auth status`.")
        XCTAssertEqual(codex.hint(offersSignIn: true), "To check it in Terminal, run `codex login status`.")
        let local = Assistant(id: .localModel, name: "Local Provider", status: .unchecked, fix: "start the server")
        XCTAssertEqual(local.hint(offersSignIn: false), "Start the server.")
    }

    func testASignedOutAssistantSignsInHereOrRunsItsAppsCommandWithItsWarning() {
        let codex = Assistant(
            id: .codex, name: "Codex", status: .signedOut, fix: "run `codex login`", kind: .commandLineApp(.codex))
        XCTAssertEqual(
            codex.hint(offersSignIn: true),
            "Sign in to Codex in your browser. If another Codex sign-in is open, finish it first.")
        let claude = Assistant(
            id: .claudeCode, name: "Claude Code", status: .signedOut, kind: .commandLineApp(.claudeCode))
        XCTAssertEqual(claude.hint(offersSignIn: true), "Sign in to Claude Code in your browser.")
        XCTAssertEqual(
            codex.hint(offersSignIn: false),
            "`codex login` signs out the Codex account you use now first. Run `codex login` in Terminal.")
        XCTAssertEqual(claude.hint(offersSignIn: false), "Run `claude auth login` in Terminal.")
        let other = Assistant(id: .codex, name: "Other", status: .signedOut, fix: "sign in from its own app")
        XCTAssertEqual(other.hint(offersSignIn: false), "Sign in from its own app.", "no command to name")
    }

    func testThePickerMarksOnlyAnAssistantThatIsntInstalled() {
        for status in Assistant.Status.allCases {
            let assistant = Assistant(id: .codex, name: "Codex", status: status)
            XCTAssertEqual(assistant.menuTitle, status == .notInstalled ? "Codex (Not Installed)" : "Codex")
        }
    }

    func testTheRequirementFollowsWhatTheAssistantRunsAndAnOlderDaemonsAssistantHasNone() {
        let codex = Assistant(id: .codex, name: "Codex", status: .ready, kind: .commandLineApp(.codex))
        XCTAssertEqual(codex.requirement, "Codex needs its command-line app.")
        let local = Assistant(id: .localModel, name: "Local Provider", status: .ready, kind: .modelServer)
        XCTAssertEqual(
            local.requirement, "Local Provider sends your requests to a model server on your Mac, such as Ollama.")
        XCTAssertNil(Assistant(id: .codex, name: "Codex", status: .ready).requirement)
    }
}
