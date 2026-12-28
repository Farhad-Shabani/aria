import Foundation

enum CallSurface: Equatable {
    struct Recording: Equatable {
        /// `nil` until the first words arrive, for a session that began before Aria opened.
        let since: Date?
        /// The time where the clock stands still while nothing is recorded.
        let heldAt: Date?
        let warning: Warning?
        let isStopping: Bool

        /// `nil` once it only writes its last words.
        var announcement: String? {
            if isStopping { return nil }
            if let warning { return warning.message }
            return heldAt == nil ? "Aria is transcribing." : "Transcription is paused."
        }

        /// What takes the clock's place. `nil` while the clock runs.
        @MainActor var label: String? {
            if isStopping { return PillState.transcribing.label() }
            guard let heldAt else { return nil }
            guard let since else { return "paused" }
            return "paused · \(SystemTranscriptionClock.elapsed(since: since, at: heldAt))"
        }
    }

    /// What costs words or a whole side while the recording goes on.
    enum Warning: Equatable {
        case macAudio, microphone
        case storage
        case lostAudio, lowDisk, slowDisk, textOnly

        /// Nothing is recorded while the session is held, so nothing is lost either.
        init?(flow: SessionFlow?, compromises: SessionCompromises, isHeld: Bool) {
            if isHeld {
                return nil
            } else if flow?.isMacAudioFailing == true {
                self = .macAudio
            } else if flow?.microphone == .failing {
                self = .microphone
            } else if compromises.textOnlyReason == .storageUnavailable {
                self = .storage
            } else if compromises.audioSaving == .incomplete {
                self = .lostAudio
            } else if compromises.isLowOnSpace {
                self = .lowDisk
            } else if compromises.audioSaving == .late {
                self = .slowDisk
            } else if compromises.textOnlyReason == .notExplained {
                self = .textOnly
            } else {
                return nil
            }
        }

        var label: String {
            switch self {
            case .macAudio: "can’t hear your Mac"
            case .microphone: "can’t hear you"
            case .storage: "not recording you"
            case .lostAudio: "some audio not saved"
            case .lowDisk: "disk almost full"
            case .slowDisk: "slow disk"
            case .textOnly: "text only"
            }
        }

        var message: String {
            switch self {
            case .macAudio: "Aria can’t hear your Mac."
            case .microphone: "Aria can’t hear you."
            case .storage:
                "Aria can’t open its storage, so it leaves out your microphone. Check that your keychain is unlocked."
            case .lostAudio: "Aria couldn’t save some of the audio. The transcript goes on."
            case .lowDisk: "Your Mac has less than 1 GB free. Free some space to keep transcribing."
            case .slowDisk: "Your disk is slow, so the audio isn’t saved yet. The transcript goes on."
            case .textOnly: "Aria keeps only the text this time, without your microphone."
            }
        }
    }

    enum Problem: Equatable {
        case noAccess
        case failed(label: String, message: String)

        var label: String {
            switch self {
            case .noAccess: Warning.macAudio.label
            case .failed(let label, _): label
            }
        }
    }

    case alert(CallAlert)
    case question(SessionQuestion)
    case recording(Recording)
    case finishing
    /// `writer` writes the note, or gets the text in a few seconds.
    case writing(writer: String)
    /// The text waits until Low Power Mode is off.
    case waitingForPower
    case ready(hasNote: Bool)
    case transcriptEmpty
    case problem(Problem)

    /// How long it shows before it leaves. `nil` never leaves by itself.
    var life: Duration? {
        switch self {
        case .alert: .seconds(10)
        case .ready, .waitingForPower: .seconds(20)
        case .problem(.failed): .seconds(8)
        case .transcriptEmpty: .seconds(2)
        case .question, .recording, .finishing, .writing, .problem(.noAccess): nil
        }
    }

    /// An empty transcript has nothing to click, so it leaves on time even under the pointer.
    var staysUnderPointer: Bool { self != .transcriptEmpty }

    @MainActor var showsClock: Bool {
        if case .recording(let recording) = self { recording.warning == nil && recording.label == nil } else { false }
    }

    /// The states the status pill has no mark for.
    var hasDot: Bool {
        switch self {
        case .recording(let recording): recording.heldAt != nil && !recording.isStopping
        case .alert, .question, .waitingForPower: true
        case .finishing, .writing, .ready, .transcriptEmpty, .problem: false
        }
    }

    var opens: Bool {
        switch self {
        case .recording, .finishing, .writing, .waitingForPower, .ready: true
        case .alert, .question, .transcriptEmpty, .problem: false
        }
    }

    var announcement: String? {
        switch self {
        case .alert(let alert): "\(alert.callTitle). Aria can transcribe it."
        case .question(let question): question.callTitle
        case .waitingForPower: "Aria finishes the transcript once Low Power Mode is off."
        case .ready(let hasNote): hasNote ? "The note is ready." : "The transcript is ready."
        case .problem(.noAccess): SystemTranscriptionStatus.Failure.permissionDenied.message
        case .problem(.failed(_, let message)): message
        case .recording(let recording): recording.announcement
        case .writing(let writer): "\(writer) is writing a note. To stop it, choose Stop Writing."
        case .finishing: "Aria is finishing the transcript."
        case .transcriptEmpty: "No transcript text."
        }
    }
}
