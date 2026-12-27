/// The daemon's state outranks the pill's.
enum MenuBarState: Equatable {
    case ready
    case listening
    case systemTranscription(SystemTranscriptionStatus.Activity)
    case working
    case done
    /// The daemon starting or stopping.
    case switching
    case stopped
    case attention
    case updateAvailable

    init(
        daemon: DaemonState, pill: PillState?, systemTranscription: SystemTranscriptionStatus.Activity?,
        didSystemTranscriptionFail: Bool, isUpdateAvailable: Bool
    ) {
        switch (daemon, pill) {
        case (.stopped, _): self = .stopped
        case (.working, _): self = .switching
        case (.running, .recording): self = .listening
        case (.running, .transcribing), (.running, .delivering), (.running, .preparingAsk), (.running, .asking):
            self = .working
        case (.running, .delivered), (.running, .replied), (.running, .undone): self = .done
        case (.running, .noSpeech), (.running, .failed), (.running, .noReply): self = .attention
        case (.running, .cancelled), (.running, .interrupted), (.running, .excluded), (.running, .noTextField),
            (.running, .returnDropped), (.running, .undoRefused), (.running, nil):
            if systemTranscription == .finishing {
                self = .working
            } else if let systemTranscription {
                self = .systemTranscription(systemTranscription)
            } else if didSystemTranscriptionFail {
                self = .attention
            } else {
                self = isUpdateAvailable ? .updateAvailable : .ready
            }
        }
    }

    var accessibilityLabel: String {
        switch self {
        case .ready: return "Aria"
        case .listening: return "Aria, listening"
        case .systemTranscription(.hearing): return "Aria, transcribing"
        case .systemTranscription(.paused): return "Aria, transcription paused"
        case .systemTranscription(.asking(isHearing: true)):
            return "Aria, transcribing, has a question"
        case .systemTranscription(.asking(isHearing: false)): return "Aria, transcription paused, has a question"
        case .systemTranscription(.finishing): return "Aria, working"
        case .working: return "Aria, working"
        case .done: return "Aria, done"
        case .switching: return "Aria, starting or stopping"
        case .stopped: return "Aria, stopped"
        case .attention: return "Aria, needs attention"
        case .updateAvailable: return "Aria, update available"
        }
    }
}
