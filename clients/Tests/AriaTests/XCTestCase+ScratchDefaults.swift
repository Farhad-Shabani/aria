import XCTest

extension XCTestCase {
    /// Empty preferences that go away with the test.
    func scratchDefaults() -> UserDefaults {
        let suite = "AriaTests-\(UUID().uuidString)"
        addTeardownBlock { UserDefaults(suiteName: suite)?.removePersistentDomain(forName: suite) }
        return UserDefaults(suiteName: suite)!
    }
}
