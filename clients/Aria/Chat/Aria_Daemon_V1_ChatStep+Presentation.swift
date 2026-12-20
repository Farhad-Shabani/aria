extension Aria_Daemon_V1_ChatStep {
    func title(skill: String) -> String {
        let text = label(skill: skill)
        return text.prefix(1).uppercased() + text.dropFirst() + "…"
    }

    func label(skill: String) -> String {
        switch self {
        case .thinking: return "thinking"
        case .reading: return "reading"
        case .searching: return "searching"
        case .running: return "running"
        case .skill: return skill.isEmpty ? "loading a skill" : "skill: \(skill)"
        case .unspecified, .UNRECOGNIZED: return "working"
        }
    }
}
