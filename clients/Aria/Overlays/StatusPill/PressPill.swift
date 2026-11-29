import AppKit

/// The press the pill follows, read from the daemon's dictation events: the
/// recording it opened last, where that recording's text goes, the app it
/// started in, its microphone, and the voice heard in it.
@MainActor
struct PressPill {
    /// Where the last recording captures, as its CAPTURING event says.
    private(set) var capturedOn: CapturedOn?
    /// The last recording a chat press started. Its events carry no sign of
    /// the chat, so the press reports it.
    private(set) var askRecording: RunID?
    private var heard = HeardSpeaker()
    /// The recording the daemon opened last. Only its opening event names it.
    private var lastRecording: UInt64?
    /// The app in front when that recording opened: where its words go.
    private var startApp = StartApp(bundleID: nil)
    /// That recording's route, which also only its opening event names.
    private var route = Aria_Daemon_V1_TranscriptRoute.unspecified

    /// The voice in the press on screen.
    var voice: HeardSpeaker.Voice? { heard.voice }

    /// Takes in one event and returns what it changes in front. `foreground`
    /// is the picker's foreground, never the fallback: a streamed segment and
    /// a dropped Return build on it alone. `nil` is the stream going away.
    mutating func apply(
        _ event: Aria_Daemon_V1_DictationEvent?,
        foreground: PillPicker.Foreground?,
        now: Date,
        frontmostApp: @MainActor () -> NSRunningApplication?
    ) -> PillChange? {
        guard let event else {
            heard.apply(nil)
            lastRecording = nil
            capturedOn = nil
            // A new daemon numbers its recordings from 1 again.
            askRecording = nil
            return .reset
        }
        if event.stage == .recording {
            lastRecording = event.recordingID
            route = event.route
            startApp = StartApp(bundleID: frontmostApp()?.bundleIdentifier)
            capturedOn = nil
        }
        if event.stage == .capturing, event.recordingID == lastRecording {
            capturedOn = CapturedOn(event)
        }
        heard.apply(event)
        if let foreground, let state = foreground.state.segment(event.stage, startApp: startApp) {
            return .show(state, run: foreground.run)
        }
        let run = lastRecording.map(RunID.recording)
        // It follows the terminal stage, whose pill it keeps.
        if event.stage == .returnDropped {
            return .show(.returnDropped(after: foreground?.state), run: run)
        }
        guard let state = PillState(event, now: now, frontApp: frontmostApp()?.localizedName) else { return nil }
        // Text handed back ends only its own recording's pill, never a
        // refusal that beat its last event here.
        guard let shown = state.pill(for: route) else { return .clear(ifRun: run) }
        return .show(shown, run: run)
    }

    /// Marks a recording a chat press started, so its pill glows. Returns
    /// whether it marked one.
    mutating func noteAsk(_ run: RunID) -> Bool {
        // A ticket is Aria's work anyway; only the recording needs marking.
        guard case .recording = run else { return false }
        askRecording = run
        return true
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
        case .delivered: self = .delivered(DeliveryOutcome(event.outcome), words: Int(event.wordCount))
        case .cancelled: self = .cancelled
        case .failed where [.deliveryTargetChanged, .deliveryInterrupted].contains(event.errorCode):
            self = .interrupted
        case .failed where event.errorCode == .applicationExcluded: self = .excluded(frontApp())
        case .failed where event.errorCode == .noTextField: self = .noTextField
        case .failed: self = .failed(event.errorCode.dictationMessage)
        // A segment or a voice arrives while the speaker is still talking,
        // so it says nothing about the press.
        case .segmentTranscribed, .segmentDelivered, .segmentQueued, .speakerChanged: return nil
        // Names the microphone of a press already recording.
        case .capturing: return nil
        // Follows the terminal stage, whose pill it keeps.
        case .returnDropped: return nil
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

    /// Text only handed back ends with its caller, which shows what comes
    /// next: an ask, a prompt, or setup's try-out.
    func pill(for route: Aria_Daemon_V1_TranscriptRoute) -> PillState? {
        if case .delivered = self, route == .transcriptOnly { return nil }
        return self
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

extension Aria_Daemon_V1_ErrorCode {
    /// What a failed press says. The daemon logs a code; a person reads this.
    fileprivate var dictationMessage: String {
        switch self {
        case .noSpeech: return "no speech"
        case .captureFailed: return "couldn’t record"
        case .transcriptionFailed: return "couldn’t transcribe"
        case .deliveryFailed, .deliveryTimeout: return "couldn’t type"
        case .recordingTimeout, .overallTimeout: return "timed out"
        default: return "couldn’t dictate"
        }
    }
}
