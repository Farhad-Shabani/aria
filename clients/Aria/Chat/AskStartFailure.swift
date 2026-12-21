struct AskStartFailure: Equatable {
    let label: String
    let message: String
    private(set) var opensSettingsFile = false

    static let unconfirmed = Self(label: "check chat", message: ChatAsk.unconfirmed)
    static let incompleteRecording = Self(
        label: "not sent · incomplete recording",
        message: "Aria didn’t send your question because the recording was incomplete. Ask again.")
}

extension AskStartFailure {
    init(_ failure: DaemonFailure) {
        if failure.isOffline {
            label = "background service off"
            message = DaemonFailure.offlineMessage
            return
        }
        switch failure {
        case .refused(.invalidRequest):
            label = "chat folder unavailable"
            message =
                "Aria couldn’t choose a chat folder. Check assistant.workdir and assistant.project_roots for missing folders or duplicate project names."
            opensSettingsFile = true
        case .refused(.settingsInvalid):
            label = "settings unavailable"
            message = "Aria couldn’t read your settings. Check your settings file."
            opensSettingsFile = true
        case .refused(.internal):
            label = "couldn’t prepare ask"
            message = "Aria couldn’t prepare your question. Check that Aria can access its folders."
        case .refused(.applicationExcluded):
            label = "off in this app"
            message = "Aria is off in this app. Turn it on in Settings > Apps."
        case .refused(.busy):
            label = "busy"
            message = ChatAsk.message(for: .busy)
        case .refused(.assistantSignedOut):
            label = "assistant signed out"
            message = ChatAsk.message(for: .assistantSignedOut)
        case .refused(.assistantUnavailable):
            label = "assistant not installed"
            message = ChatAsk.message(for: .assistantUnavailable)
        case .refused(.captureFailed), .refused(.permissionDenied):
            label = "couldn’t record"
            message = "Aria couldn’t record your question. Check microphone access in System Settings."
        case .refused(.transcriptionFailed):
            label = "couldn’t transcribe"
            message = "Aria couldn’t transcribe your question. Check your speech model in Settings."
        case .refused(.speechModelUnavailable):
            label = "speech model unavailable"
            message = "Aria couldn’t load the speech model. Check your speech model in Settings."
        case .timeout, .refused(.overallTimeout), .refused(.recordingTimeout):
            label = "ask timed out"
            message = "Aria took too long to respond. Ask again."
        case .unimplemented, .invalidResponse:
            label = "ask unavailable"
            message = "Aria couldn’t start your question. Restart Aria, then ask again."
        default:
            label = "couldn’t start ask"
            message = "Aria couldn’t start your question. Try again."
        }
    }
}
