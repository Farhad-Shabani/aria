import Combine

/// The recording whose words go into the palette's field. The button starts one here. The Aria key
/// and the wake word start theirs in the daemon, which then types or copies the words itself.
@MainActor
final class PaletteDictation: ObservableObject {
    enum Recorder {
        case palette, daemon
    }

    enum Phase: Equatable {
        case idle
        case starting
        case recording(UInt64, by: Recorder)
        case transcribing(UInt64, by: Recorder)
        /// The words are in the field, but a press meant to stop the recording may still come.
        /// It must not send them.
        case landed(by: Recorder)

        /// Whether Return and Esc act on the recording instead of the page, and Tab picks nothing.
        var takesKeys: Bool {
            switch self {
            case .starting, .recording(_, by: .palette), .transcribing(_, by: .palette), .landed(by: .palette): true
            case .idle, .recording(_, by: .daemon), .transcribing(_, by: .daemon), .landed(by: .daemon): false
            }
        }

        var daemonDelivers: Bool {
            switch self {
            case .recording(_, by: .daemon), .transcribing(_, by: .daemon): true
            case .idle, .starting, .recording(_, by: .palette), .transcribing(_, by: .palette), .landed: false
            }
        }

        /// Whether a press starts or stops a recording now.
        var canToggle: Bool {
            switch self {
            case .idle, .recording: true
            case .starting, .transcribing, .landed: false
            }
        }

        var title: String {
            switch self {
            case .idle: "Dictate"
            case .starting: "Starting Dictation"
            case .recording: "Stop Dictation"
            case .transcribing, .landed: "Transcribing"
            }
        }
    }

    struct Effects {
        var record:
            @MainActor (
                _ onRecording: @escaping @MainActor (UInt64) -> Void,
                _ onTranscribing: @escaping @MainActor () -> Void
            ) async throws -> DictationClient.Outcome
        var stop: @MainActor (UInt64) async throws -> Void
        /// Lasts as long as a press meant to stop the recording may still come.
        var latePresses: @MainActor () async -> Void

        static var live: Self {
            Self(
                record: { onRecording, onTranscribing in
                    // Manual mode would stop another client's recording.
                    try await DictationClient.start(
                        stop: .onSilence, projectDirectory: nil, timeout: DictationClient.pressTimeout,
                        escapeCancels: true, onRecording: onRecording, onTranscribing: onTranscribing)
                },
                stop: DictationClient.stop,
                latePresses: { try? await Task.sleep(for: .milliseconds(500)) })
        }
    }

    private static let unfinished = "Aria couldn’t finish dictation. Try again."

    @Published private(set) var phase = Phase.idle
    @Published private(set) var failure: String?
    /// Kept once cancelled, so a new recording can wait for it. The daemon may refuse an overlap.
    private var recording: Task<Void, Never>?
    private var landing: Task<Void, Never>?
    private let effects: Effects

    init(effects: Effects = .live) { self.effects = effects }

    func toggle(onHeard: @escaping (String) -> Void) {
        switch phase {
        case .idle: start(onHeard: onHeard)
        case .recording(let id, let recorder): stop(id, by: recorder)
        case .starting, .transcribing, .landed: break
        }
    }

    func cancel() {
        if failure != nil { failure = nil }
        guard phase.takesKeys else { return }
        recording?.cancel()
        phase = .idle
    }

    /// Runs `press` once the recording ends, so cancel it first.
    func afterRecording(_ press: @escaping @MainActor () -> Void) {
        guard let recording else { return press() }
        Task {
            await recording.value
            press()
        }
    }

    /// `nil` is the event stream going away.
    func apply(_ event: Aria_Daemon_V1_DictationEvent?, typesHere: @autoclosure () -> Bool) {
        switch event?.stage {
        case .recording?:
            release()
            guard let event, event.route == .deliver, typesHere() else { return }
            cancel()
            phase = .recording(event.recordingID, by: .daemon)
        case .transcribing?, .delivering?:
            if phase.daemonDelivers { recordingEnded() }
        case .delivered?:
            if phase.daemonDelivers { land(by: .daemon) }
        case .failed?, .cancelled?, nil:
            release()
        default:
            break
        }
    }

    /// Lets go of a recording the daemon delivers, which goes on without the palette.
    func release() {
        if phase.daemonDelivers || phase == .landed(by: .daemon) { phase = .idle }
    }

    private func start(onHeard: @escaping (String) -> Void) {
        failure = nil
        phase = .starting
        let ending = recording
        recording = Task {
            await ending?.value
            guard !Task.isCancelled else { return }
            do {
                let outcome = try await effects.record(
                    { id in if !Task.isCancelled { self.phase = .recording(id, by: .palette) } },
                    { if !Task.isCancelled { self.recordingEnded() } })
                guard !Task.isCancelled else { return }
                finish()
                guard case .heard(let transcript) = outcome, !transcript.text.isEmpty else { return }
                // An edit to the field cancels, and this is one, so the words go in first.
                onHeard(transcript.text)
                land(by: .palette)
            } catch {
                guard !Task.isCancelled else { return }
                finish()
                failure = Self.message(for: error)
            }
        }
    }

    private func stop(_ id: UInt64, by recorder: Recorder) {
        failure = nil
        phase = .transcribing(id, by: recorder)
        Task {
            do {
                try await effects.stop(id)
            } catch {
                guard phase == .transcribing(id, by: recorder) else { return }
                phase = .recording(id, by: recorder)
                failure = Self.unfinished
            }
        }
    }

    private func recordingEnded() {
        if case .recording(let id, let recorder) = phase { phase = .transcribing(id, by: recorder) }
    }

    private func finish() {
        recording = nil
        phase = .idle
    }

    private func land(by recorder: Recorder) {
        phase = .landed(by: recorder)
        landing?.cancel()
        landing = Task {
            await effects.latePresses()
            if !Task.isCancelled, case .landed = phase { phase = .idle }
        }
    }

    private static func message(for error: Error) -> String? {
        let failure = error as? DaemonFailure
        if failure?.isOffline == true { return DaemonFailure.offlineMessage }
        return switch failure {
        case .cancelled, .refused(.cancelled): nil
        case .refused(.noSpeech): "Aria didn’t hear anything. Try again."
        case .refused(.busy): "Aria is busy. Try again in a moment."
        case .refused(.captureFailed), .refused(.permissionDenied):
            "Aria couldn’t record. Check microphone access in System Settings."
        case .refused(.transcriptionFailed), .refused(.speechModelUnavailable):
            "Aria couldn’t transcribe the recording. Check your speech model in Settings."
        default: unfinished
        }
    }
}
