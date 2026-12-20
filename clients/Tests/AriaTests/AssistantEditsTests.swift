import XCTest

@testable import Aria

final class AssistantEditsTests: XCTestCase {
    func testModelEditsPreserveTheOtherAssistantAndDefaultClearsTheChoice() {
        var snapshot = Aria_Daemon_V1_Settings()
        snapshot.assistantID = .claudeCode
        var pending = Aria_Daemon_V1_SettingsPatch()
        AssistantEdits.setModelID("claude-choice", for: .claudeCode, in: &pending)
        AssistantEdits.setModelID("codex-choice", for: .codex, in: &pending)
        pending.apply(to: &snapshot)
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "claude-choice")
        snapshot.assistantID = .codex
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "codex-choice")
        var reset = Aria_Daemon_V1_SettingsPatch()
        AssistantEdits.setModelID("", for: .codex, in: &reset)
        reset.apply(to: &snapshot)
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "")
        snapshot.assistantID = .claudeCode
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "claude-choice")
        reset.apply(to: &pending)
        XCTAssertEqual(pending.assistantModels.count, 2)
        XCTAssertEqual(pending.assistantModels.first { $0.assistantID == .codex }?.modelID, "")
        XCTAssertEqual(pending.assistantModels.first { $0.assistantID == .claudeCode }?.modelID, "claude-choice")
        AssistantEdits.setModelID("codex-later", for: .codex, in: &pending)
        XCTAssertEqual(pending.assistantModels.count, 2)
        XCTAssertEqual(pending.assistantModels.first { $0.assistantID == .codex }?.modelID, "codex-later")
        pending.assistantID = .antigravity
        pending.apply(to: &snapshot)
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "", "the new assistant starts with its own default")
        AssistantEdits.setModelID("agy-choice", for: .antigravity, in: &pending)
        pending.apply(to: &snapshot)
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "agy-choice")
        snapshot.assistantID = .codex
        XCTAssertEqual(AssistantEdits.modelID(in: snapshot), "codex-later")
    }

    func testModelIDsRejectOptionsWhitespaceAndOversizedValues() {
        for modelID in ["", "provider/model-1.2:latest", "opus", "gpt-example", "family\u{200D}v2"] {
            XCTAssertTrue(AssistantEdits.isValidModelID(modelID))
        }
        let invalid = ["--help", "-\u{200D}a", "model name", "model\n", "a\u{85}b", "a\u{7F}b"]
        for modelID in invalid + [String(repeating: "a", count: 201)] {
            XCTAssertFalse(AssistantEdits.isValidModelID(modelID))
        }
    }
}
