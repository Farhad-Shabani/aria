/// What the running session does without. Only the status and Start's reply tell.
struct SessionCompromises: Equatable, Sendable {
    /// Why it keeps no audio, and so leaves out the microphone.
    enum TextOnlyReason: Equatable, Sendable {
        case notExplained, storageUnavailable
    }

    enum AudioSaving: Equatable, Sendable {
        /// The audio waits in memory.
        case late
        case incomplete
    }

    var textOnlyReason: TextOnlyReason?
    var audioSaving: AudioSaving?
    var isLowOnSpace = false
    /// The language code from the settings that the speech model doesn't know.
    var unsupportedLanguage: String?
}

extension SessionCompromises {
    init(_ wire: Aria_Daemon_V1_GetSystemTranscriptionStatusResponse) {
        self.init(
            textOnlyReason: .init(wire.textOnlyReason), audioSaving: .init(wire.audioSaving),
            isLowOnSpace: wire.lowDiskSpace,
            unsupportedLanguage: wire.unsupportedLanguage.isEmpty ? nil : wire.unsupportedLanguage)
    }
}

extension SessionCompromises.TextOnlyReason {
    init?(_ wire: Aria_Daemon_V1_TextOnlyReason) {
        switch wire {
        case .notExplained: self = .notExplained
        case .storageUnavailable: self = .storageUnavailable
        case .unspecified, .UNRECOGNIZED: return nil
        }
    }
}

extension SessionCompromises.AudioSaving {
    fileprivate init?(_ wire: Aria_Daemon_V1_AudioSaving) {
        switch wire {
        case .late: self = .late
        case .incomplete: self = .incomplete
        case .onTime, .unspecified, .UNRECOGNIZED: return nil
        }
    }
}
