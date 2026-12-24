enum GlassSetting {
    /// Covers the search bar too. The name dates from when only the pill was glass, and changing it
    /// would lose people's choice.
    static let enabledKey = "statusPillGlassEnabled"
    static let isEnabledByDefault = true

    @MainActor static func showsGlass(isEnabled: Bool, reduceTransparency: Bool, increaseContrast: Bool) -> Bool {
        WindowServerGlass.isAvailable && isEnabled && !reduceTransparency && !increaseContrast
    }
}
