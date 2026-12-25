import Foundation

@main
enum Launch {
    @MainActor
    static func main() {
        #if DEBUG
            if isTestHost { return TestHost.main() }
        #endif
        AriaApp.main()
    }

    #if DEBUG
        /// The tests run inside the app. The real one would open a second Aria beside the person's
        /// own, on the same shortcuts and daemon.
        static var isTestHost: Bool {
            ProcessInfo.processInfo.environment["ARIA_TEST_HOST"] != nil
        }
    #endif
}
