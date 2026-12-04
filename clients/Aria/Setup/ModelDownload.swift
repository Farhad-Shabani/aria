import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "ModelDownload")

/// Fetches one model where Settings lists it, and nothing else: the
/// settings stay, and the background service keeps running, Mac Audio
/// included.
@MainActor
final class ModelDownload: ObservableObject {
    struct Effects {
        var download:
            (
                Aria_Setup_V1_DownloadModelRequest,
                @escaping @Sendable (Aria_Setup_V1_SetupEvent) -> Void
            ) async throws -> Aria_Setup_V1_DownloadModelSummary
    }

    enum State: Equatable {
        case idle
        case downloading(ModelTransfer?)
        /// The model is in place, and Aria catches up with it.
        case finishing
        case failed(String)
    }

    /// Settings downloads the speaker model or a speech model, nothing else.
    static func failure(_ modelID: String) -> String {
        modelID == SetupStatus.speakerModelID
            ? "Aria couldn’t download speaker recognition. Try again."
            : "Aria couldn’t download the speech model. Try again."
    }

    private struct Run {
        let model: String
        var state: State
    }

    /// The model the run fetches, so only its own row shows the run.
    @Published private var run: Run?

    var model: String? { run?.model }
    var state: State { run?.state ?? .idle }

    func state(of model: String) -> State {
        run?.model == model ? state : .idle
    }

    var isRunning: Bool {
        switch state {
        case .downloading, .finishing: true
        case .idle, .failed: false
        }
    }

    private let effects: Effects
    private let runner: SetupRunner
    private var task: Task<Void, Never>?

    init(effects: Effects, runner: SetupRunner) {
        self.effects = effects
        self.runner = runner
    }

    /// `downloaded` runs only once the model is in place, never after a failure.
    func start(_ modelID: String, then downloaded: @escaping @MainActor () async -> Void) {
        guard task == nil else { return }
        run = Run(model: modelID, state: .downloading(nil))
        task = Task {
            defer { task = nil }
            do {
                try await runner.run { try await fetch(modelID) }
                run?.state = .finishing
                await downloaded()
                reset()
            } catch  where Task.isCancelled {
                reset()
            } catch SetupClientError.cancelled {
                reset()
            } catch {
                log.error("Model download failed: \(String(describing: error), privacy: .private)")
                run?.state = .failed(SetupClientError.message(for: error, otherwise: Self.failure(modelID)))
            }
        }
    }

    private func fetch(_ modelID: String) async throws {
        var request = Aria_Setup_V1_DownloadModelRequest()
        request.modelID = modelID
        _ = try await effects.download(request) { event in
            Task { @MainActor in self.absorb(event) }
        }
    }

    func cancel() {
        task?.cancel()
    }

    private func reset() {
        run = nil
    }

    private func absorb(_ event: Aria_Setup_V1_SetupEvent) {
        guard case .downloading = state else { return }
        switch event.event {
        case .download(let progress):
            if let transfer = ModelTransfer(progress) { run?.state = .downloading(transfer) }
        case .started, nil: break
        }
    }
}

extension ModelDownload.Effects {
    static var live: Self {
        .init(download: { request, onEvent in
            try await SetupClient.downloadModel(request, onEvent: onEvent)
        })
    }
}
