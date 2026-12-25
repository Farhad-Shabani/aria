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

    /// The preference that holds it. Nil when macOS or Sparkle does.
    @MainActor var preference: (key: String, isOnByDefault: Bool)? {
        switch self {
        case .statusPill: (StatusController.enabledKey, StatusController.isEnabledByDefault)
        case .glass: (GlassSetting.enabledKey, GlassSetting.isEnabledByDefault)
        case .inlinePreview: (GhostController.enabledKey, GhostController.isEnabledByDefault)
        case .captions: (CaptionState.enabledKey, CaptionState.isEnabledByDefault)
        case .openAtLogin, .checkForUpdates, .installUpdates: nil
        }
    }
}
