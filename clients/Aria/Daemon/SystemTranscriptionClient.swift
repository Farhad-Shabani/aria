import Foundation
import GRPCCore
import GRPCProtobuf

struct SystemTranscriptionSnapshot: Sendable, Equatable {
    let isRunning: Bool
    /// The running session's file, or the last one's. `nil` before any session.
    let transcriptFile: URL?
    let isUnlabeled: Bool
    /// How the last session ended on its own. `nil` while one runs, after
    /// Stop, and before any session.
    let ending: SystemTranscriptionEnding?
    var flow: SessionFlow?
    var callAlert: CallAlert?
    var compromises = SessionCompromises()
}

enum SystemTranscriptionEnding: Sendable, Equatable {
    case stopped
    case failed(Aria_Daemon_V1_ErrorCode)
}

struct SystemTranscriptionStarted: Sendable, Equatable {
    let isUnlabeled: Bool
    var transcriptFile: URL?
    var sessionID: String?
    var textOnlyReason: SessionCompromises.TextOnlyReason?
}

enum SystemTranscriptionClient {
    static func start(callAlert: UInt32?) async throws -> SystemTranscriptionStarted {
        let sent = Aria_Daemon_V1_StartSystemTranscriptionRequest(callAlert: callAlert)
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .start(request: ClientRequest(message: sent), options: options) { response in
                    SystemTranscriptionStarted(try response.message)
                }
        }
    }

    /// Stop answers once the session's final decode has drained.
    static func stop() async throws {
        try await DaemonTransport.call(timeout: .seconds(30)) { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .stop(request: ClientRequest(message: .init()), options: options) { try $0.message }
        }
    }

    static func status() async throws -> SystemTranscriptionSnapshot {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .getStatus(request: ClientRequest(message: .init()), options: options) {
                    SystemTranscriptionSnapshot(try $0.message)
                }
        }
    }

    static func pause(_ sessionID: String) async throws {
        let sent = Aria_Daemon_V1_PauseSessionRequest.with { $0.sessionID = sessionID }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .pauseSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// Ends a pause.
    static func goOn(_ sessionID: String) async throws {
        let sent = Aria_Daemon_V1_ContinueSessionRequest.with { $0.sessionID = sessionID }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .continueSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// Turning it off keeps what the microphone already recorded.
    static func setMicrophone(in sessionID: String, isOn: Bool) async throws {
        try await setMicrophone(
            .with {
                $0.sessionID = sessionID
                $0.on = isOn
            })
    }

    /// Leaves the microphone as it is. Works on an ended session too.
    static func deleteYourWords(in sessionID: String) async throws {
        try await setMicrophone(
            .with {
                $0.sessionID = sessionID
                $0.deleteRecorded = true
            })
    }

    private static func setMicrophone(_ sent: Aria_Daemon_V1_SetSessionMicrophoneRequest) async throws {
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .setSessionMicrophone(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// An answer that ends the session waits for its last words, as Stop does.
    static func answer(_ question: SessionQuestion.ID, _ answer: SessionAnswer) async throws {
        let sent = Aria_Daemon_V1_AnswerSessionRequest.with {
            $0.sessionID = question.sessionID
            $0.questionID = question.number
            $0.answer = .init(answer)
        }
        try await DaemonTransport.call(timeout: .seconds(30)) { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .answerSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// Returns `false` when the choice lasts only until the daemon exits.
    static func turnOffCallAlerts(_ callAlert: UInt32) async throws -> Bool {
        let sent = Aria_Daemon_V1_TurnOffCallAlertsRequest.with { $0.callAlert = callAlert }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .turnOffCallAlerts(request: ClientRequest(message: sent), options: options) { try $0.message.saved }
        }
    }

    /// `seenDeadlines` names the sessions whose deadline the person has seen.
    static func listUnsaved(seenDeadlines: [String], query: String) async throws -> UnsavedTranscriptList {
        let sent = Aria_Daemon_V1_ListUnsavedTranscriptsRequest.with {
            $0.showsSessions = true
            $0.seenDeadlines = seenDeadlines
            $0.query = query
        }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .listUnsaved(request: ClientRequest(message: sent), options: options) { response in
                    let message = try response.message
                    guard !message.unsavedDir.isEmpty else { throw DaemonFailure.invalidResponse }
                    let unsavedDir = URL(filePath: message.unsavedDir, directoryHint: .isDirectory)
                    return UnsavedTranscriptList(
                        transcripts: try message.transcripts.map { try UnsavedTranscript($0, in: unsavedDir) },
                        isHistoryFull: message.historyFull, unsavedDir: unsavedDir,
                        sessions: message.sessionsUnavailable
                            ? nil : try message.sessions.compactMap { try SavedSession($0) },
                        matching: Set(message.transcripts.filter(\.hasQuery_p).map(\.name)))
                }
        }
    }

    static func finish(_ session: SavedSession) async throws {
        let sent = Aria_Daemon_V1_FinishSessionRequest.with { $0.sessionID = session.id }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .finishSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    static func restore(_ session: SavedSession) async throws {
        let sent = Aria_Daemon_V1_RestoreSessionRequest.with { $0.sessionID = session.id }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .restoreSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// If the daemon is finishing the session, this waits for that work to stop.
    static func delete(_ session: SavedSession) async throws {
        let sent = Aria_Daemon_V1_DeleteSessionRequest.with { $0.sessionID = session.id }
        try await DaemonTransport.call(timeout: .seconds(30)) { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .deleteSession(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    static func readUnsaved(_ transcript: UnsavedTranscript) async throws -> UnsavedTranscriptText {
        let sent = Aria_Daemon_V1_ReadUnsavedTranscriptRequest.with {
            $0.name = transcript.name
        }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .readUnsaved(request: ClientRequest(message: sent), options: options) { response in
                    let message = try response.message
                    switch message.read {
                    case .whole: return .whole(message.text)
                    case .truncated: return .truncated(message.text)
                    case .unspecified, .unavailable, .UNRECOGNIZED: throw DaemonFailure.invalidResponse
                    }
                }
        }
    }

    /// `copied` is the SHA-256 of a copy. The daemon then refuses once the transcript says something
    /// else.
    static func discardUnsaved(_ transcript: UnsavedTranscript, copied: Data?) async throws {
        let sent = Aria_Daemon_V1_DiscardUnsavedTranscriptRequest.with {
            $0.name = transcript.name
            if let copied { $0.copiedSha256 = copied }
        }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .discardUnsaved(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }

    /// A long transcript written to a network volume can outlast the default.
    static let exportTimeout = Duration.seconds(60)

    /// Hands the transcript to `receive` a chunk at a time, in order, once the daemon accepts
    /// `destination`. It's whole only once this returns.
    static func exportUnsaved(
        _ transcript: UnsavedTranscript, to destination: URL, receive: @escaping @Sendable (Data) throws -> Void
    ) async throws {
        let sent = Aria_Daemon_V1_ExportUnsavedTranscriptRequest.with {
            $0.name = transcript.name
            $0.destination = destination.path(percentEncoded: false)
        }
        try await DaemonTransport.call(timeout: exportTimeout) { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .exportUnsaved(request: ClientRequest(message: sent), options: options) { response in
                    for try await message in response.messages {
                        try receive(message.chunk)
                    }
                }
        }
    }

    /// The daemon sends an empty path for no file.
    static func transcriptFile(atPath path: String) -> URL? {
        path.isEmpty ? nil : URL(filePath: path)
    }
}

extension Aria_Daemon_V1_StartSystemTranscriptionRequest {
    /// The app shows what a session records and puts its questions to the person. So every session
    /// it starts follows calls and saves its audio.
    init(callAlert: UInt32?) {
        self.init()
        followsCalls = true
        showsRecording = true
        if let callAlert { self.callAlert = callAlert }
    }
}

extension SystemTranscriptionSnapshot {
    init(_ wire: Aria_Daemon_V1_GetSystemTranscriptionStatusResponse) {
        self.init(
            isRunning: wire.running,
            transcriptFile: SystemTranscriptionClient.transcriptFile(atPath: wire.transcriptPath),
            isUnlabeled: wire.speakerModelMissing, ending: .init(wire),
            flow: wire.hasFlow ? SessionFlow(wire.flow) : nil,
            callAlert: wire.hasCallAlert ? CallAlert(wire.callAlert) : nil, compromises: SessionCompromises(wire))
    }
}

extension SystemTranscriptionStarted {
    init(_ wire: Aria_Daemon_V1_StartSystemTranscriptionResponse) {
        self.init(
            isUnlabeled: wire.speakerModelMissing,
            transcriptFile: SystemTranscriptionClient.transcriptFile(atPath: wire.transcriptPath),
            sessionID: wire.sessionID.isEmpty ? nil : wire.sessionID,
            textOnlyReason: .init(wire.textOnlyReason))
    }
}

extension SystemTranscriptionEnding {
    fileprivate init?(_ wire: Aria_Daemon_V1_GetSystemTranscriptionStatusResponse) {
        switch wire.ending {
        case .stopReason: self = .stopped
        case .errorMessage: self = .failed(wire.errorCode)
        case nil: return nil
        }
    }
}

extension UnsavedTranscript {
    /// A transcript the daemon listed in `folder`. Its name must be a plain file name there.
    init(_ wire: Aria_Daemon_V1_UnsavedTranscript, in folder: URL) throws {
        guard !wire.name.isEmpty, !wire.name.contains("/"), ![".", ".."].contains(wire.name), wire.hasStartedAt
        else { throw DaemonFailure.invalidResponse }
        self.init(
            name: wire.name, path: folder.appending(path: wire.name, directoryHint: .notDirectory),
            startedAt: wire.startedAt.date, duration: wire.duration.timeInterval,
            sessionID: wire.hasSessionID ? wire.sessionID : nil)
    }
}
