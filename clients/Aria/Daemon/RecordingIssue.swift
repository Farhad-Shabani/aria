enum RecordingIssue: Equatable, Sendable {
    case gap
    case truncated

    init?(_ issue: Aria_Daemon_V1_HistoryRecordingIssue) {
        switch issue {
        case .gap: self = .gap
        case .truncated: self = .truncated
        case .unspecified, .UNRECOGNIZED: return nil
        }
    }
}
