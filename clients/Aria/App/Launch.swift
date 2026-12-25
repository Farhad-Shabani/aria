import Foundation

@main
enum Launch {
    /// The tests run inside the app. Hosting them in the real one would open a second Aria beside
    /// the person's own, on the same shortcuts and daemon. The scheme sets this for tests only.
    static var isTestHost: Bool {
        ProcessInfo.processInfo.environment["ARIA_TEST_HOST"] != nil
    }

    @MainActor
    static func main() {
        if isTestHost { TestHost.main() } else { AriaApp.main() }
    }
}
