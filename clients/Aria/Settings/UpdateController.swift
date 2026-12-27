import Combine
import Sparkle
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "UpdateController")

@MainActor
final class UpdateController: ObservableObject {
    // Sparkle's update alert changes these too, so they only follow its KVO.
    @Published private(set) var canCheck = false
    @Published private(set) var checksAutomatically = false
    @Published private(set) var installsAutomatically = false
    @Published private(set) var availableVersion: String?

    private let updaterDelegate: OfferingDelegate
    private let driverDelegate: ReminderDriverDelegate
    private let controller: SPUStandardUpdaterController

    init() {
        let available = AvailableUpdate()
        // Debug builds are version 0.0.0 and would replace themselves.
        #if DEBUG
            let starting = false
        #else
            let starting = true
            if let installed = Bundle.main.shortVersion { available.restore(installed: installed) }
        #endif
        updaterDelegate = OfferingDelegate(available: available)
        driverDelegate = ReminderDriverDelegate(available: available)
        controller = SPUStandardUpdaterController(
            startingUpdater: starting,
            updaterDelegate: updaterDelegate,
            userDriverDelegate: driverDelegate
        )
        controller.updater.publisher(for: \.canCheckForUpdates).assign(to: &$canCheck)
        controller.updater.publisher(for: \.automaticallyChecksForUpdates).assign(to: &$checksAutomatically)
        controller.updater.publisher(for: \.automaticallyDownloadsUpdates).assign(to: &$installsAutomatically)
        available.$version.assign(to: &$availableVersion)
    }

    var isUpdateAvailable: Bool { availableVersion != nil }

    var actionTitle: String {
        availableVersion.map { "Update to \($0)…" } ?? "Check for Updates…"
    }

    func setChecksAutomatically(_ on: Bool) {
        controller.updater.automaticallyChecksForUpdates = on
    }

    func setInstallsAutomatically(_ on: Bool) {
        controller.updater.automaticallyDownloadsUpdates = on
    }

    func checkForUpdates() {
        controller.checkForUpdates(nil)
    }
}

/// Ends a check whose update waits in the menu.
private struct WaitsInMenu: LocalizedError {
    var errorDescription: String? { "The update waits in Aria’s menu." }
}

private final class OfferingDelegate: NSObject, SPUUpdaterDelegate {
    private let available: AvailableUpdate
    private let launch = ContinuousClock.now

    init(available: AvailableUpdate) {
        self.available = available
    }

    // Sparkle checks for nothing newer while it holds an update, so a held one goes stale.
    // Declining it keeps the scheduled checks going, and a click offers the latest release.
    func updater(
        _ updater: SPUUpdater,
        shouldProceedWithUpdate update: SUAppcastItem,
        updateCheck: SPUUpdateCheck
    ) throws {
        let isScheduled = updateCheck == .updatesInBackground
        let installsQuietly = isScheduled && updater.automaticallyDownloadsUpdates
        available.set(installsQuietly ? nil : update.displayVersionString)
        let offer = UpdateOffer(
            isScheduled: isScheduled,
            isCritical: update.isCriticalUpdate,
            installsAutomatically: updater.automaticallyDownloadsUpdates,
            sinceLaunch: launch.duration(to: .now)
        )
        if offer == .menu { throw WaitsInMenu() }
    }

    func updaterDidNotFindUpdate(_ updater: SPUUpdater, error: any Error) {
        available.set(nil)
    }

    func updater(
        _ updater: SPUUpdater,
        userDidMake choice: SPUUserUpdateChoice,
        forUpdate update: SUAppcastItem,
        state: SPUUserUpdateState
    ) {
        if choice == .skip { available.set(nil) }
    }

    func updater(_ updater: SPUUpdater, didAbortWithError error: any Error) {
        guard !(error is WaitsInMenu) else { return }
        let error = error as NSError
        // Sparkle reports a check that found nothing as an abort too.
        let foundNothing = error.domain == SUSparkleErrorDomain && error.code == Int(SUError.noUpdateError.rawValue)
        guard !foundNothing else { return }
        log.error(
            "Update aborted: code \(error.code, privacy: .public), \(error.localizedDescription, privacy: .private)"
        )
    }
}

// Sparkle calls its user driver's delegate on the main thread.
private final class ReminderDriverDelegate: NSObject, SPUStandardUserDriverDelegate {
    private let available: AvailableUpdate

    init(available: AvailableUpdate) {
        self.available = available
    }

    var supportsGentleScheduledUpdateReminders: Bool { true }

    // An automatic install that needs the person waits behind the menu's update item.
    // A critical update interrupts, but only near launch, where Sparkle brings it to the front.
    func standardUserDriverShouldHandleShowingScheduledUpdate(
        _ update: SUAppcastItem,
        andInImmediateFocus immediateFocus: Bool
    ) -> Bool {
        update.isCriticalUpdate && immediateFocus
    }

    func standardUserDriverWillHandleShowingUpdate(
        _ handleShowingUpdate: Bool,
        forUpdate update: SUAppcastItem,
        state: SPUUserUpdateState
    ) {
        guard !handleShowingUpdate else { return }
        let available = available
        let version = update.displayVersionString
        MainActor.assumeIsolated { available.set(version) }
    }
}
