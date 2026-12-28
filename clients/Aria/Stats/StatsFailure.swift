enum StatsFailure: Error, Equatable {
    case offline, busy, savedByNewerAria, unsupported, unreadable, resetUncertain

    init(loading error: any Error) {
        self =
            switch error as? DaemonFailure {
            case let failure? where failure.isOffline: .offline
            case .refused(.busy): .busy
            case .refused(.unsupported): .savedByNewerAria
            case .unimplemented: .unsupported
            default: .unreadable
            }
    }

    /// Only a refusal before the daemon began proves that every total is still there.
    init(resetting error: any Error) {
        self =
            switch error as? DaemonFailure {
            case .refused(.busy): .busy
            case .refused(.unsupported): .savedByNewerAria
            case .unimplemented: .unsupported
            default: .resetUncertain
            }
    }

    var message: String {
        switch self {
        case .offline: DaemonFailure.offlineMessage
        case .busy: "Aria is busy. Try again in a moment."
        case .savedByNewerAria: "A newer version of Aria saved your stats. Update Aria to see them."
        case .unsupported: "Update and restart Aria to see your stats."
        case .unreadable: "Aria couldn’t load your stats. Try again."
        case .resetUncertain: "Aria couldn’t confirm that your stats were reset. Check them before you try again."
        }
    }
}
