import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SttEngineChange")

/// Sets dictation's speech-to-text engine. The daemon swaps the engine once
/// it sees the settings write, so the current one keeps working until then.
@MainActor
final class SttEngineChange: ObservableObject {
    struct Effects {
        var run:
            (
                Aria_Setup_V1_SetSttEngineRequest,
                @escaping @Sendable (Aria_Setup_V1_SetupEvent) -> Void
            ) async throws -> Aria_Setup_V1_SetSttEngineSummary
    }

    enum State: Equatable {
        case idle
        case downloading(ModelTransfer?)
        /// Setup checks the models or writes the settings, which takes a moment.
        case finishing
        case failed(String)
    }

    static let failure = "Aria couldn’t change the speech model. Try again."

    private struct Run {
        let engine: String
        let language: String?
        var state: State
    }

    /// Kept after a failure, so the picker row can say which change failed.
    @Published private var run: Run?

    var engine: String? { run?.engine }
    /// Nil when the change keeps the saved language.
    var language: String? { run?.language }
    var state: State { run?.state ?? .idle }

    var isRunning: Bool {
        switch state {
        case .downloading, .finishing: true
        case .idle, .failed: false
        }
    }

    var hasFailed: Bool {
        failureMessage != nil
    }

    var failureMessage: String? {
        if case .failed(let message) = state { message } else { nil }
    }

    var runningEngine: String? { isRunning ? engine : nil }

    private let effects: Effects
    private let runner: SetupRunner
    private var task: Task<Void, Never>?

    init(effects: Effects, runner: SetupRunner) {
        self.effects = effects
        self.runner = runner
    }

    /// `ended` runs however the run ends, even cancelled, since an interrupt
    /// can land after the settings were written.
    func start(
        _ engine: String, language: String? = nil, installedOnly: Bool = false,
        replacingLanguageIn settings: DaemonSettings? = nil,
        then ended: @escaping @MainActor () async -> Void
    ) {
        guard task == nil else { return }
        run = Run(engine: engine, language: language, state: .finishing)
        task = Task {
            defer { task = nil }
            // A cancel must not reach `ended`, which reads back what was saved.
            func settle() async { await Task { await ended() }.value }
            var request = Aria_Setup_V1_SetSttEngineRequest()
            request.engineID = engine
            request.installedOnly = installedOnly
            if let language { request.sttLanguage = language }
            @MainActor func change() async throws {
                _ = try await effects.run(request) { event in
                    Task { @MainActor in self.absorb(event) }
                }
            }
            do {
                try await runner.run {
                    if let settings, let language {
                        try await settings.replaceLanguage(with: language, engine: engine, using: change)
                    } else {
                        try await change()
                    }
                }
            } catch  where Task.isCancelled {
            } catch SetupClientError.cancelled {
            } catch {
                log.error("Speech model change failed: \(String(describing: error), privacy: .private)")
                // Still running until settled, since `start` refuses another change until then.
                await settle()
                run?.state = .failed(SetupClientError.message(for: error, otherwise: Self.failure))
                return
            }
            await settle()
            run = nil
        }
    }

    func cancel() {
        task?.cancel()
    }

    func forgetFailure() {
        if hasFailed { run = nil }
    }

    private func absorb(_ event: Aria_Setup_V1_SetupEvent) {
        guard isRunning else { return }
        switch event.event {
        case .started(.models): run?.state = .downloading(nil)
        case .download(let progress):
            if let transfer = ModelTransfer(progress) { run?.state = .downloading(transfer) }
        case .started(.settings): run?.state = .finishing
        case .started, nil: break
        }
    }
}

extension SttEngineChange.Effects {
    static var live: Self {
        .init(run: { request, onEvent in try await SetupClient.setSttEngine(request, onEvent: onEvent) })
    }
}
