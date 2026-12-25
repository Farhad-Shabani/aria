import Foundation
import GRPCCore
import GRPCProtobuf

@MainActor
enum DaemonCommands {
    private static let retryDelay = Duration.seconds(5)

    static func run(with composer: Composer) async {
        let socket = RuntimeFiles.daemonSocketURL
        let (attempts, attempt) = AsyncStream.makeStream(of: Void.self, bufferingPolicy: .bufferingNewest(1))
        let watch = Task {
            while !Task.isCancelled {
                for await _ in RuntimeDirectoryWatch.changes(of: socket.deletingLastPathComponent()) {
                    attempt.yield()
                }
                // A watch that ends found its folder moved or missing.
                try? await Task.sleep(for: retryDelay)
            }
        }
        defer { watch.cancel() }
        var retry: Task<Void, Never>?
        for await _ in attempts where FileManager.default.fileExists(atPath: socket.path) {
            retry?.cancel()
            // The transport logs why.
            try? await attach(composer)
            composer.detach()
            // The stream can end while the daemon stays, which changes no file.
            retry = Task {
                try? await Task.sleep(for: retryDelay)
                if !Task.isCancelled { attempt.yield() }
            }
        }
    }

    private static func attach(_ composer: Composer) async throws {
        try await DaemonTransport.call(timeout: nil) { client, options in
            let (answers, answer) = AsyncStream.makeStream(of: Aria_Daemon_V1_AttachInputMethodRequest.self)
            try await Aria_Daemon_V1_InputMethodService.Client(wrapping: client).attach(
                options: options,
                requestProducer: { writer in
                    for await answer in answers { try await writer.write(answer) }
                },
                onResponse: { response in
                    defer { answer.finish() }
                    for try await command in response.messages {
                        let outcome = await run(command, with: composer)
                        answer.yield(
                            .with {
                                $0.commandID = command.id
                                $0.outcome = .init(outcome)
                            })
                    }
                })
        }
    }

    private static func run(
        _ request: Aria_Daemon_V1_AttachInputMethodResponse, with composer: Composer
    ) async -> CompositionOutcome {
        switch request.command {
        case .compose(let compose):
            await composer.compose(
                compose.text, id: compose.compositionID,
                in: FocusedField.in(pid_t(truncatingIfNeeded: compose.processID)))
        case .end(let end) where end.end == .remove:
            await composer.remove(id: end.compositionID)
        case .end(let end):
            await composer.keep(id: end.compositionID)
        case nil:
            .refused
        }
    }
}

extension Aria_Daemon_V1_CompositionOutcome {
    fileprivate init(_ outcome: CompositionOutcome) {
        self =
            switch outcome {
            case .applied: .applied
            case .refused: .refused
            case .unconfirmed: .unconfirmed
            }
    }
}
