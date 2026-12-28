import Combine
import Foundation

struct ReleaseAnnouncement: Equatable {
    let id: String
    let title: String
    let detail: String
    let summary: String
    let destination: SettingsRow

    /// Return nil for a quiet release. Keep the ID across releases until the
    /// news changes, so people who dismissed it don't see it again.
    static func current(for models: SpeechModels) -> Self? {
        guard let upgrade = models.upgrade else { return nil }
        return Self(
            id: "speech-model-ultra-\(upgrade.id)", title: "New \(upgrade.label) Version",
            detail: "Get \(upgrade.benefit)", summary: "Get \(upgrade.benefit) with \(upgrade.label)",
            destination: .speechModel)
    }
}

@MainActor
final class ReleaseAnnouncements: ObservableObject {
    @Published private(set) var unread: ReleaseAnnouncement?
    private static let readKey = "lastReadMenuAnnouncement"
    private let defaults: UserDefaults
    private var observation: AnyCancellable?

    init(setup: SetupStatus, defaults: UserDefaults = .standard) {
        self.defaults = defaults
        observation = setup.$speechModels
            .map(ReleaseAnnouncement.current)
            .removeDuplicates()
            .sink { [weak self] item in
                self?.unread = item?.id == defaults.string(forKey: Self.readKey) ? nil : item
            }
    }

    func dismiss(_ announcement: ReleaseAnnouncement) {
        defaults.set(announcement.id, forKey: Self.readKey)
        unread = nil
    }
}
