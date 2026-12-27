import Combine
import Foundation
import Sparkle

@MainActor
final class AvailableUpdate: ObservableObject {
    static let versionKey = "availableUpdateVersion"

    @Published private(set) var version: String?
    private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
    }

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

enum UpdateOffer {
    case sparkle
    case menu

    /// Must stay below the time after launch in which Sparkle brings an alert to the front.
    /// Sparkle holds a later one, and checks for nothing newer meanwhile.
    private static let launchWindow = Duration.milliseconds(2500)

    init(isScheduled: Bool, isCritical: Bool, installsAutomatically: Bool, sinceLaunch: Duration) {
        let interrupts = isCritical && sinceLaunch < Self.launchWindow
        self = !isScheduled || installsAutomatically || interrupts ? .sparkle : .menu
    }
}
