import Combine

/// A page to show when the Settings window may not exist yet.
@MainActor
final class SettingsPaneRequest: ObservableObject {
    enum Destination: Equatable {
        case pane(SettingsPane)
        case row(SettingsRow)
    }

    @Published var destination: Destination?
}
