import GRPCCore
import GRPCProtobuf

enum StatsClient {
    static func report() async throws -> StatsReport {
        try await DaemonTransport.call { client, options in
            try await Aria_Daemon_V1_StatsService.Client(wrapping: client)
                .get(request: ClientRequest(message: .init()), options: options) { try StatsReport($0.message) }
        }
    }

    /// A lost reply doesn't mean the reset failed. Retrying could delete newer totals.
    static func reset() async throws {
        try await DaemonTransport.call { client, options in
            _ = try await Aria_Daemon_V1_StatsService.Client(wrapping: client)
                .reset(request: ClientRequest(message: .init()), options: options) { try $0.message }
        }
    }
}
