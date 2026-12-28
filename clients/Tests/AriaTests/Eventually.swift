@MainActor
func eventually(_ condition: () -> Bool) async {
    for _ in 0..<1000 where !condition() { await Task.yield() }
}

/// As `eventually`, for work that waits on a clock.
@MainActor
func settled(_ condition: () -> Bool) async {
    for _ in 0..<500 where !condition() { try? await Task.sleep(for: .milliseconds(2)) }
}
