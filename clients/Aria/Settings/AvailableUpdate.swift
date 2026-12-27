import Combine
import Foundation
import Sparkle

/// The newer version Aria found, kept until the person installs or skips it.
@MainActor
final class AvailableUpdate: ObservableObject {
    static let versionKey = "availableUpdateVersion"

    @Published private(set) var version: String?
    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

    /// Brings back the version found before Aria quit, unless `installed` has caught up with it.
    func restore(installed: String) {
        guard let saved = defaults.string(forKey: Self.versionKey) else { return }
        let isNewer =
            SUStandardVersionComparator.default.compareVersion(saved, toVersion: installed) == .orderedDescending
        set(isNewer ? saved : nil)
    }

    func set(_ version: String?) {
        self.version = version
        defaults.set(version, forKey: Self.versionKey)
    }
}

/// Who offers an update that a check found.
enum UpdateOffer {
    /// Sparkle, in its own window or by installing it quietly.
    case sparkle
    /// The menu's update item. A click on it checks again.
    case menu

    /// Sparkle takes an alert this soon after launch as one that may come to the front. It allows 3 seconds.
    private static let launchWindow = Duration.milliseconds(2500)

    init(isScheduled: Bool, isCritical: Bool, installsAutomatically: Bool, sinceLaunch: Duration) {
        let interrupts = isCritical && sinceLaunch < Self.launchWindow
        self = !isScheduled || installsAutomatically || interrupts ? .sparkle : .menu
    }
}
