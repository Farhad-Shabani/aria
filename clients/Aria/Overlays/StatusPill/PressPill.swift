import AppKit

@MainActor
struct PressPill {
    /// Where the last recording captures, as its CAPTURING event says.
    private(set) var capturedOn: CapturedOn?
    /// Where the last recording's project names stand. Nil without a
    /// project, or for one with no names.
    private(set) var vocabulary: VocabularyReadiness?
    /// Whether the last recording is too quiet, as its LOUDNESS events say.
    private(set) var isTooQuiet = false

    private struct Recording {
        enum Source {
            case stream
            case awaitingCall
            case interruptedBeforeCall
            case awaitingStream
            case ask
        }

        let id: UInt64
        var route: Aria_Daemon_V1_TranscriptRoute
        var source: Source

        var run: RunID { .recording(id) }
        var isAsk: Bool { source == .awaitingStream || source == .ask }

        func isShown(in foreground: PillPicker.Foreground?) -> Bool {
            foreground?.run == run && foreground?.state.isRecording == true
        }
    }

    private var heard = HeardSpeaker()
    private var recording: Recording?
    /// The app in front when that recording opened: where its words go.
    private var startApp = StartApp(bundleID: nil)

    var voice: HeardSpeaker.Voice? { heard.voice }

    var askRecording: RunID? {
        guard let recording, recording.isAsk else { return nil }
        return recording.run
    }

    /// `foreground` is the picker's foreground, never the fallback: a streamed
    /// segment and a dropped Return build on it alone. `nil` is the stream
    /// going away.
    mutating func apply(
        _ event: Aria_Daemon_V1_DictationEvent?,
        foreground: PillPicker.Foreground?,
        now: Date,
        promptName: @MainActor (RunID) -> String?,
        frontmostApp: @MainActor () -> NSRunningApplication?
    ) -> PillChange? {
        guard let event else {
            clearRecordingDetails()
            guard let recording, recording.source != .stream, recording.isShown(in: foreground) else {
                self.recording = nil
                return .reset
            }
            // Reconnecting doesn't replay recording starts. A restarted daemon can reuse IDs.
            self.recording?.source = recording.isAsk ? .ask : .interruptedBeforeCall
            return nil
        }
        if event.stage == .undone || event.stage == .undoRefused {
            return .show(event.stage == .undone ? .undone : .undoRefused, run: .recording(event.recordingID))
        }
        if event.stage == .recording {
            if recording?.source == .awaitingStream, recording?.id == event.recordingID {
                recording?.source = .ask
                return nil
            }
            let couldBeAsk = event.route == .transcriptOnly || event.route == .unspecified
            let source: Recording.Source = couldBeAsk && foreground?.state == .preparingAsk ? .awaitingCall : .stream
            beginRecording(Recording(id: event.recordingID, route: event.route, source: source))
            startApp = StartApp(bundleID: frontmostApp()?.bundleIdentifier)
        }
        if event.stage == .capturing, event.recordingID == recording?.id {
            capturedOn = CapturedOn(event)
        }
        if event.stage == .vocabulary, event.recordingID == recording?.id {
            vocabulary = VocabularyReadiness(event.readiness)
        }
        if event.stage == .loudness, event.recordingID == recording?.id {
            isTooQuiet = event.loudness == .tooQuiet
        }
        heard.apply(event)
        if let foreground, let state = foreground.state.segment(event.stage, startApp: startApp) {
            return .show(state, run: foreground.run)
        }
        // It follows the terminal stage, whose pill it keeps.
        if event.stage == .returnDropped {
            return .show(.returnDropped(after: foreground?.state), run: recording?.run)
        }
        guard let state = PillState(event, now: now, frontApp: frontmostApp()?.localizedName) else { return nil }
        if event.stage == .delivered, let recording, recording.route == .transcriptOnly {
            // Local commands report whether anything was sent on their own call.
            if case .recordingWarning = state, !recording.isAsk, promptName(recording.run) == nil {
                return .update(state, ifRun: recording.run)
            }
            return .update(nil, ifRun: recording.run)
        }
        return .show(state, run: recording?.run)
    }

    mutating func noteAsk(_ id: UInt64, foreground: PillPicker.Foreground?, now: Date) -> PillChange? {
        if let recording, recording.source == .awaitingCall || recording.source == .interruptedBeforeCall {
            if recording.id == id {
                self.recording?.source = .ask
                self.recording?.route = .transcriptOnly
                return nil
            }
            guard recording.source == .interruptedBeforeCall, recording.isShown(in: foreground) else {
                self.recording?.source = .stream
                return nil
            }
        } else if foreground?.state != .preparingAsk && (foreground != nil || recording != nil) {
            return nil
        }
        beginRecording(Recording(id: id, route: .transcriptOnly, source: .awaitingStream))
        return .show(.recording(since: now), run: .recording(id))
    }

    mutating func endAsk(foreground: PillPicker.Foreground?) -> RunID? {
        guard let recording else { return nil }
        if recording.source == .awaitingCall {
            self.recording?.source = .stream
            return nil
        }
        guard recording.source != .stream, recording.isShown(in: foreground) else { return nil }
        self.recording?.source = .stream
        return recording.run
    }

    private mutating func beginRecording(_ recording: Recording) {
        self.recording = recording
        clearRecordingDetails()
    }

    private mutating func clearRecordingDetails() {
        heard.apply(nil)
        capturedOn = nil
        vocabulary = nil
        isTooQuiet = false
    }
}

extension PillState {
    init?(
        _ event: Aria_Daemon_V1_DictationEvent?,
        now: Date = Date(),
        frontApp: @autoclosure () -> String? = NSWorkspace.shared.frontmostApplication?.localizedName
    ) {
        guard let event else { return nil }
        switch event.stage {
        case .recording: self = .recording(since: now)
        case .transcribing: self = .transcribing
        case .delivering: self = .delivering
        case .delivered:
            let outcome = DeliveryOutcome(event.outcome)
            if let issue = RecordingIssue(event.recordingIssue) {
                self = .recordingWarning(issue, .delivered(outcome))
            } else {
                self = .delivered(outcome, words: Int(event.wordCount))
            }
        case .cancelled: self = .cancelled
        case .failed:
            let issue = RecordingIssue(event.recordingIssue)
            if issue == .truncated, event.errorCode == .captureFailed {
                self = .recordingWarning(.truncated, .failed(reason: nil))
                return
            }
            let failure: PillState =
                switch event.errorCode {
                case .deliveryTargetChanged, .deliveryInterrupted: .interrupted
                case .applicationExcluded: .excluded(frontApp())
                case .noTextField: .noTextField
                case .noSpeech: .noSpeech
                default: .failed(event.errorCode.dictationMessage)
                }
            self = issue.map { .recordingWarning($0, .failed(reason: failure.compactLabel)) } ?? failure
        // A segment or a voice arrives while the speaker is still talking,
        // so it says nothing about the press.
        case .segmentTranscribed, .segmentDelivered, .segmentQueued, .speakerChanged: return nil
        case .capturing, .vocabulary, .loudness: return nil
        // These depend on which press owns the pill.
        case .returnDropped, .undone, .undoRefused: return nil
        case .unspecified, .UNRECOGNIZED: return nil
        }
    }

    /// The live press after a streamed segment: queued words wait for
    /// `startApp`, typed words end the wait. Nil when the pill shows no
    /// recording.
    func segment(_ stage: Aria_Daemon_V1_DictationStage, startApp: StartApp) -> PillState? {
        guard case .recording(let since, _) = self else { return nil }
        switch stage {
        case .segmentQueued: return .recording(since: since, waitingFor: startApp)
        case .segmentDelivered: return .recording(since: since)
        default: return nil
        }
    }
}

extension DeliveryOutcome {
    init(_ code: Aria_Daemon_V1_DeliveryOutcome) {
        switch code {
        case .inserted: self = .inserted
        case .copied: self = .copied
        case .inHistory: self = .inHistory
        case .notTyped: self = .notTyped
        case .unspecified, .UNRECOGNIZED: self = .unknown
        }
    }
}

extension CapturedOn {
    /// Nil for your Mac's own microphone, for audio recorded before, and
    /// for a remote device this app doesn't know.
    init?(_ event: Aria_Daemon_V1_DictationEvent) {
        switch event.microphone {
        case .phone: self = .attachedPhone
        case .remote(let remote):
            switch remote.device {
            case .phone: self = .remote(.phone)
            case .watch: self = .remote(.watch)
            case .unspecified, .UNRECOGNIZED: return nil
            }
        case .device, nil: return nil
        }
    }
}

extension VocabularyReadiness {
    /// Nil for a project with no names, and for a readiness this app
    /// doesn't know.
    init?(_ readiness: Aria_Daemon_V1_VocabularyReadiness) {
        switch readiness {
        case .loading: self = .loading
        case .ready: self = .ready
        case .empty, .unspecified, .UNRECOGNIZED: return nil
        }
    }
}

extension Aria_Daemon_V1_ErrorCode {
    /// What a failed press says. The daemon logs a code; a person reads this.
    fileprivate var dictationMessage: String {
        switch self {
        case .captureFailed: return "couldn’t record"
        case .transcriptionFailed: return "couldn’t transcribe"
        case .speechModelUnavailable: return "speech model unavailable"
        case .deliveryFailed, .deliveryTimeout: return "couldn’t type"
        case .recordingTimeout, .overallTimeout: return "timed out"
        default: return "couldn’t dictate"
        }
    }
}
