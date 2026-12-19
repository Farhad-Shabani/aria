import Foundation

/// The app runs one setup task at a time because `aria setup` rejects overlapping changes.
@MainActor
final class SetupRunner: ObservableObject {
    @Published private(set) var isRunning = false

    func run<Value>(_ work: () async throws -> Value) async throws -> Value {
        guard !isRunning else { throw SetupClientError.busy }
        isRunning = true
        defer { isRunning = false }
        return try await work()
    }
}
