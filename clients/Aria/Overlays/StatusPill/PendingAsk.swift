import Foundation

struct PendingAsk: Equatable {
    let ticket: UInt64
    var step: Aria_Daemon_V1_ChatStep
    var skill: String
    let since: Date

    var stepLabel: String { Self.label(of: step, skill: skill) }

    static func title(of step: Aria_Daemon_V1_ChatStep, skill: String) -> String {
        let text = label(of: step, skill: skill)
        return text.prefix(1).uppercased() + text.dropFirst() + "…"
    }

    private static func label(of step: Aria_Daemon_V1_ChatStep, skill: String) -> String {
        step == .skill && !skill.isEmpty ? "using \(skill)" : step.label
    }
}

extension Aria_Daemon_V1_ChatStep {
    fileprivate var label: String {
        switch self {
        case .thinking: return "thinking"
        case .reading: return "reading"
        case .searching: return "searching"
        case .running: return "running"
        case .skill: return "using a skill"
        case .unspecified, .UNRECOGNIZED: return "working"
        }
    }
}
