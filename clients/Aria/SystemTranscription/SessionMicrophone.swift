enum SessionMicrophone: Equatable, Sendable {
    case off, on
    /// It is open, but Aria keeps none of its audio until it hears the call.
    case waiting
    /// It should be on, but Aria can't open it.
    case failing
}

extension SessionMicrophone {
    /// `nil` when the session can't record it, or the daemon never does.
    init?(_ wire: Aria_Daemon_V1_SessionMicrophone) {
        switch wire {
        case .off: self = .off
        case .on: self = .on
        case .waiting: self = .waiting
        case .failing: self = .failing
        case .unspecified, .UNRECOGNIZED: return nil
        }
    }
}
