import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "PromptRunner")

/// Runs one prompt on a history entry at a time. Starting another cancels the one before.
@MainActor
final class PromptRunner: ObservableObject {
    struct Effects {
        /// Runs a prompt on a history entry, typing nothing, and returns its
        /// ticket. The daemon reads the entry in full and saves the reply.
        var run: (_ entry: UInt64, _ source: PromptSource) async throws -> UInt64
        var cancel: (UInt64) async throws -> Void
    }

    private static let keptTickets = 16

    /// The last run started or shown here. `nil` once it is canceled or released.
    @Published private(set) var result: PromptRun?
    private var task: Task<Void, Never>?
    private var generation = 0
    @Published private var starting = 0
    /// Tickets of runs started here, kept a while after so their late events
    /// stay out of the pill too.
    private var tickets: [UInt64] = []
    private let effects: Effects

    init(effects: Effects) { self.effects = effects }

    func start(_ source: PromptSource, named name: String, on input: HistoryItem) {
        cancel()
        generation += 1
        let generation = generation
        result = PromptRun(promptName: name, source: source, input: input)
        starting += 1
        task = Task {
            do {
                // A cancel must not reach this call. The daemon may already have the prompt, and then only
                // its ticket can stop it.
                let ticket = try await Task { try await effects.run(input.id, source) }.value
                remember(ticket)
                starting -= 1
                guard !Task.isCancelled else {
                    cancel(ticket: ticket)
                    return
                }
                guard generation == self.generation else { return }
                result?.started(ticket: ticket)
            } catch {
                starting -= 1
                guard generation == self.generation, !Task.isCancelled else { return }
                result?.fail(Self.failure(for: error, running: source))
            }
        }
    }

    /// Runs the same prompt on the same entry again, once the last one ended.
    func retry() {
        guard let result, !result.isRunning, let source = result.source else { return }
        start(source, named: result.promptName, on: result.input)
    }

    func show(saved result: PromptResult, on input: HistoryItem) {
        cancel()
        self.result = PromptRun(saved: result, on: input)
    }

    /// Stops the prompt, which then saves nothing.
    func cancel() {
        task?.cancel()
        task = nil
        if let result, result.isRunning, let ticket = result.ticket { cancel(ticket: ticket) }
        result = nil
    }

    /// Lets go of the run, which goes on unseen. The daemon saves its reply in the entry's thread.
    func release() {
        generation += 1
        task = nil
        result = nil
    }

    func apply(_ event: Aria_Daemon_V1_ChatEvent?) {
        result?.apply(event)
    }

    /// Whether the status pill should leave this ticket's events alone.
    func shows(ticket: UInt64) -> Bool {
        tickets.contains(ticket)
    }

    /// Also for a run canceled meanwhile, which the daemon may already have.
    var awaitsTicket: Bool { starting > 0 }

    private func remember(_ ticket: UInt64) {
        tickets.append(ticket)
        if tickets.count > Self.keptTickets { tickets.removeFirst() }
    }

    private func cancel(ticket: UInt64) {
        Task {
            do {
                try await effects.cancel(ticket)
            } catch {
                log.error("Canceling a prompt failed: \(String(describing: error), privacy: .private)")
            }
        }
    }

    private static func failure(for error: Error, running source: PromptSource) -> PromptRun.Failure {
        if let failure = error as? HistoryFailure { return .init(failure.message) }
        let failure = error as? DaemonFailure
        if failure?.isOffline == true { return .init(DaemonFailure.offlineMessage) }
        if source == .builtInNote, failure == .refused(.busy) { return .init(PromptRun.notFinal) }
        if case .refused(let code)? = failure { return .init(code: code) }
        return .init(PromptRun.failed)
    }
}

extension PromptRunner.Effects {
    @MainActor static var live: Self {
        .init(
            run: { entry, source in try await ChatClient.runPromptForReply(entry: entry, source: source) },
            cancel: { ticket in try await ChatClient.cancel(ticket: ticket) })
    }
}
