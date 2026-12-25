import Foundation
import GRPCCore
import GRPCProtobuf

/// The daemon's health checks. `hotkeyService` is not a gRPC service; the
/// daemon reports its hotkey listener under that name.
enum HealthClient {
    /// Serving while the hotkey listener is armed. Mirrors
    /// `HOTKEY_HEALTH_SERVICE` in the daemon.
    static let hotkeyService = "aria.hotkey"

    private static let livenessTimeout = Duration.milliseconds(500)

    /// Whether `service` is serving. A daemon that does not answer is not.
    static func isServing(_ service: String) async -> Bool {
        (try? await check(service)) ?? false
    }

    /// An accepted connection isn't enough. The daemon binds its socket before it
    /// reads its settings, and keeps it bound while it shuts down.
    static func liveness(socket: URL = RuntimeFiles.daemonSocketURL) async -> DaemonLiveness {
        do {
            return try await check("", timeout: livenessTimeout, socket: socket) ? .ready : .starting
        } catch DaemonFailure.unavailable {
            return .notRunning
        } catch {
            return .starting
        }
    }

    private static func check(
        _ service: String, timeout: Duration = DaemonTransport.defaultTimeout,
        socket: URL = RuntimeFiles.daemonSocketURL
    ) async throws -> Bool {
        var request = Grpc_Health_V1_HealthCheckRequest()
        request.service = service
        let sent = request
        return try await DaemonTransport.call(timeout: timeout, socket: socket) { client, options in
            try await Grpc_Health_V1_Health.Client(wrapping: client)
                .check(request: ClientRequest(message: sent), options: options) {
                    try $0.message.status == .serving
                }
        }
    }
}
