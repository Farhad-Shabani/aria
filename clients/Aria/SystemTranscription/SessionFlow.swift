struct SessionFlow: Equatable, Sendable {
    let sessionID: String
    /// The app it records alone. `nil` while it records everything the Mac plays.
    var appName: String?
    /// The website or app of the call it follows, also while it records everything the Mac plays.
    var callName: String?
    var isPaused = false
    var question: SessionQuestion?
    /// It records no more and is writing its last words.
    var hasEnded = false
    /// `nil` when the session can't record it. While the session is held, this is its state once
    /// the session continues.
    var microphone: SessionMicrophone?
    /// It recorded something that can be deleted, also after it was left out.
    var hasMicrophoneAudio = false
    var isMacAudioFailing = false
    /// Aria can't tell whether an app is in a call.
    var areAppsUnreadable = false

    var isInCall: Bool { callName != nil }

    /// Nothing is recorded.
    var isHeld: Bool { hasEnded || isPaused || question?.holdsRecording == true }

    var heldLabel: String? {
        guard isHeld else { return nil }
        if hasEnded { return "Finishing" }
        return isWaiting ? "Waiting" : "Paused"
    }

    /// An unknown question doesn't say whether Aria paused.
    private var isWaiting: Bool { !isPaused && question?.kind == .unknown }

    var title: String {
        guard isHeld else { return source ?? Self.everythingTitle }
        if hasEnded { return "Finishing the transcript…" }
        return isWaiting ? "Waiting for your answer" : "Transcription paused"
    }

    static let everythingTitle = "Transcribing your Mac’s audio"

    static func callTitle(for name: String?, otherwise fallback: String = "Call") -> String {
        name.map { "\($0) call" } ?? fallback
    }

    static func transcriptTitle(callName: String?) -> String {
        callTitle(for: callName, otherwise: "Transcript")
    }

    var source: String? { appName.map { "Transcribing \($0)" } }
}

struct SessionQuestion: Equatable, Sendable {
    /// Names the question in its session, so a late answer never lands on another one.
    struct ID: Hashable, Sendable {
        let sessionID: String
        let number: UInt32
    }

    enum Kind: Equatable, Sendable {
        case callOver, anotherCall, slept
        case unknown
    }

    struct Choice: Equatable, Sendable, Identifiable {
        let title: String
        let answer: SessionAnswer

        var id: SessionAnswer { answer }
    }

    let id: ID
    let kind: Kind
    /// The website or app of the call it is about.
    var callName: String?
    var canContinue = true

    /// Only `callOver` lets the recording go on. An unknown question counts as held, so a session
    /// that records nothing never looks like one that does.
    var holdsRecording: Bool { kind != .callOver }

    var callTitle: String {
        switch kind {
        case .callOver: "Is the call over?"
        case .anotherCall: SessionFlow.callTitle(for: callName, otherwise: "Another call")
        case .slept: "Still in the call?"
        case .unknown: "Keep transcribing?"
        }
    }

    var callAnswers: (first: Choice, others: [Choice]) {
        let goOn = Choice(title: "Continue", answer: .goOn)
        let end = Choice(title: "Stop", answer: .end)
        return switch kind {
        case .callOver: (end, [goOn])
        case .anotherCall:
            (
                Choice(title: "Transcribe", answer: .startNew),
                (canContinue ? [Choice(title: "Not Now", answer: .goOn)] : []) + [end]
            )
        case .slept, .unknown:
            canContinue
                ? (goOn, [Choice(title: "Start a New Transcript", answer: .startNew), end])
                : (Choice(title: "Start Again", answer: .startNew), [end])
        }
    }
}

enum SessionAnswer: Hashable, Sendable {
    case goOn
    case startNew
    case end
}

extension SessionFlow {
    /// `nil` without a session ID, since requests need it to target the session.
    init?(_ wire: Aria_Daemon_V1_SessionFlow) {
        guard !wire.sessionID.isEmpty else { return nil }
        let appName = wire.appName.isEmpty ? nil : wire.appName
        // An ended session can't be paused or answered.
        self.init(
            sessionID: wire.sessionID, appName: appName,
            callName: wire.hasCallName ? wire.callName : nil,
            isPaused: wire.paused && !wire.ended,
            question: wire.hasQuestion && !wire.ended
                ? SessionQuestion(wire.question, sessionID: wire.sessionID) : nil,
            hasEnded: wire.ended, microphone: wire.ended ? nil : SessionMicrophone(wire.microphone),
            hasMicrophoneAudio: wire.microphoneRecorded && !wire.ended,
            isMacAudioFailing: wire.macAudioFailing, areAppsUnreadable: wire.appsUnreadable)
    }
}

extension SessionQuestion {
    init(_ wire: Aria_Daemon_V1_SessionQuestion, sessionID: String) {
        let kind: Kind =
            switch wire.kind {
            case .callOver: .callOver
            case .anotherCall: .anotherCall
            case .slept: .slept
            case .unspecified, .UNRECOGNIZED: .unknown
            }
        self.init(
            id: ID(sessionID: sessionID, number: wire.id), kind: kind,
            callName: wire.callName.isEmpty ? nil : wire.callName,
            canContinue: wire.canContinue)
    }
}

extension Aria_Daemon_V1_SessionAnswer {
    init(_ answer: SessionAnswer) {
        switch answer {
        case .goOn: self = .continue
        case .startNew: self = .startNew
        case .end: self = .end
        }
    }
}
