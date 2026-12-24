enum GlassSetting {
    /// Renaming the shared key would discard the saved glass preference.
    static let enabledKey = "statusPillGlassEnabled"
    static let isEnabledByDefault = true

    @MainActor static func showsGlass(isEnabled: Bool, reduceTransparency: Bool, increaseContrast: Bool) -> Bool {
        WindowServerGlass.isAvailable && isEnabled && !reduceTransparency && !increaseContrast
    }
}
