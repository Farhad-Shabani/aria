extension Aria_Daemon_V1_AssistantId {
    var writerName: String {
        switch self {
        case .claudeCode: "Claude"
        case .codex: "Codex"
        case .antigravity: "Antigravity"
        case .localModel: "Your Mac"
        case .unspecified, .UNRECOGNIZED: "Your assistant"
        }
    }

    /// The name Settings shows. The daemon sends it only for an assistant that somebody chose.
    var fullName: String? {
        switch self {
        case .claudeCode: "Claude Code"
        case .codex, .antigravity: writerName
        case .localModel, .unspecified, .UNRECOGNIZED: nil
        }
    }
}
