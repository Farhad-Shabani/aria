import AppKit
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "InputMethod")

/// Aria copies the input method out of its app, so removing Aria leaves it
/// behind.
@MainActor
enum SelfRemoval {
    private static let ariaID = "io.github.farhad-shabani.aria.mac"
    /// Long enough for an update to put Aria back.
    private static let interval = Duration.seconds(300)

    static func run() async {
        let bundle = Bundle.main.bundleURL
        guard isInLibrary(bundle) else { return }
        do {
            try await waitUntilMissing(checkingEvery: interval) { isAriaPresent(at: ariaCopies()) }
            try FileManager.default.removeItem(at: bundle)
        } catch {
            log.error("The input method stays: \(String(describing: error), privacy: .private)")
            return
        }
        log.info("Aria is gone, so the input method removed itself")
        NSApplication.shared.terminate(nil)
    }

    /// Aria's app and its build folders hold copies that must stay.
    private static func isInLibrary(_ bundle: URL) -> Bool {
        let library = URL.libraryDirectory.appending(path: "Input Methods")
        return bundle.deletingLastPathComponent().standardizedFileURL.path == library.standardizedFileURL.path
    }

    /// An update takes Aria away for a moment, so two checks in a row must
    /// miss it.
    private static func waitUntilMissing(checkingEvery interval: Duration, isAriaPresent: () -> Bool) async throws {
        var wasMissing = false
        while true {
            let isMissing = !isAriaPresent()
            if isMissing && wasMissing { return }
            wasMissing = isMissing
            // Time asleep doesn't count, since an update sleeps too.
            try await Task.sleep(for: interval, tolerance: interval / 5, clock: .suspending)
        }
    }

    private static func isAriaPresent(at copies: [URL]) -> Bool {
        copies.contains { copy in
            FileManager.default.fileExists(atPath: copy.path)
                && !copy.pathComponents.contains { $0 == ".Trash" || $0 == ".Trashes" }
        }
    }

    private static func ariaCopies() -> [URL] {
        // macOS's own list can miss apps while it rebuilds.
        let usual = [URL.applicationDirectory, URL.homeDirectory.appending(path: "Applications")]
            .map { $0.appending(path: "Aria.app") }
        return usual + NSWorkspace.shared.urlsForApplications(withBundleIdentifier: ariaID)
    }
}
