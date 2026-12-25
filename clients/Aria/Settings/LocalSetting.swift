import Foundation

/// A switch kept outside the settings file, by the app, macOS, or Sparkle.
enum LocalSetting: CaseIterable {
    case openAtLogin
    case statusPill
    case glass
    case inlinePreview
    case captions
    case checkForUpdates
    case installUpdates

    enum Holder {
        case preference(key: String, isOnByDefault: Bool)
        case loginItem, updateChecks, updateInstalls
    }

    @MainActor var holder: Holder {
        switch self {
        case .openAtLogin: .loginItem
        case .statusPill:
            .preference(key: StatusController.enabledKey, isOnByDefault: StatusController.isEnabledByDefault)
        case .glass: .preference(key: GlassSetting.enabledKey, isOnByDefault: GlassSetting.isEnabledByDefault)
        case .inlinePreview:
            .preference(key: GhostController.enabledKey, isOnByDefault: GhostController.isEnabledByDefault)
        case .captions: .preference(key: CaptionState.enabledKey, isOnByDefault: CaptionState.isEnabledByDefault)
        case .checkForUpdates: .updateChecks
        case .installUpdates: .updateInstalls
        }
    }
}
