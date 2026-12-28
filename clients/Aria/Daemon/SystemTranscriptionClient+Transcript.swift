import Foundation
import GRPCCore
import GRPCProtobuf

extension SystemTranscriptionClient {
    static func transcript(of sessionID: String) async throws -> SessionTranscript {
        let sent = Aria_Daemon_V1_GetTranscriptRequest.with { $0.sessionID = sessionID }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .getTranscript(request: ClientRequest(message: sent), options: options) {
                    try SessionTranscript($0.message.transcript)
                }
        }
    }

    /// An empty `name` goes back to what Aria called the voice.
    static func rename(speaker: Int, to name: String, in sessionID: String) async throws -> SessionTranscript {
        let sent = Aria_Daemon_V1_RenameSpeakerRequest.with {
            $0.sessionID = sessionID
            $0.speakerID = UInt32(speaker)
            $0.name = name
        }
        return try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .renameSpeaker(request: ClientRequest(message: sent), options: options) {
                    try SessionTranscript($0.message.transcript)
                }
        }
    }

    static func retryFinalPass(of sessionID: String) async throws {
        let sent = Aria_Daemon_V1_RetryFinalPassRequest.with { $0.sessionID = sessionID }
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_SystemTranscriptionService.Client(wrapping: client)
                .retryFinalPass(request: ClientRequest(message: sent), options: options) { try $0.message }
        }
    }
}
