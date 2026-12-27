import Foundation

/// The notes the person refused, kept across launches until the daemon knows. Until then it still
/// owes them, and Aria would send the text the next time it opens.
@MainActor
final class StoppedNotes {
    private static let key = "StoppedNotes"

    private enum Pace {
        static let tryAgain = Duration.seconds(2)
        static let tries = 30
    }

    private(set) var sessions: Set<String> { didSet { save(sessions) } }
    private let save: (Set<String>) -> Void
    private let cancel: (_ sessionID: String) async throws -> Void
    private let sleep: (Duration) async throws -> Void

    init(
        sessions: Set<String>, save: @escaping (Set<String>) -> Void,
        cancel: @escaping (_ sessionID: String) async throws -> Void,
        sleep: @escaping (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    ) {
        self.sessions = sessions
        self.save = save
        self.cancel = cancel
        self.sleep = sleep
    }

    func stop(_ sessionID: String) {
        sessions.insert(sessionID)
        Task {
            // Else a late try would stop a note that the person asked for since.
            for _ in 0..<Pace.tries where sessions.contains(sessionID) {
                do {
                    try await cancel(sessionID)
                    sessions.remove(sessionID)
                    return
                } catch { try? await sleep(Pace.tryAgain) }
            }
        }
    }

    /// The daemon owes these no more.
    func forget(_ settled: Set<String>) { sessions.subtract(settled) }
}

extension StoppedNotes {
    static func live(defaults: UserDefaults = .standard) -> StoppedNotes {
        StoppedNotes(
            sessions: Set(defaults.stringArray(forKey: key) ?? []), save: { defaults.set($0.sorted(), forKey: key) },
            cancel: { try await ChatClient.cancelNote(on: $0) })
    }
}
