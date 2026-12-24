import SwiftUI

extension EnvironmentValues {
    @Entry fileprivate(set) var paletteGround = PaletteGround.frost
}

extension View {
    func paletteGround(_ ground: PaletteGround) -> some View {
        environment(\.paletteGround, ground).environment(\.usesStrongInk, ground == .highContrast)
    }
}

enum PaletteGround {
    case glass
    case frost
    /// Frost, with stronger ink on it.
    case highContrast

    /// The brand's night laid over a blur, which alone is too light for ink.
    static let night = BrandColor.deep.color.opacity(0.6)

    @MainActor static var current: PaletteGround {
        let workspace = NSWorkspace.shared
        let choice = UserDefaults.standard.object(forKey: GlassSetting.enabledKey) as? Bool
        return PaletteGround(
            isGlassEnabled: choice ?? GlassSetting.isEnabledByDefault,
            reduceTransparency: workspace.accessibilityDisplayShouldReduceTransparency,
            increaseContrast: workspace.accessibilityDisplayShouldIncreaseContrast)
    }

    @MainActor init(isGlassEnabled: Bool, reduceTransparency: Bool, increaseContrast: Bool) {
        if GlassSetting.showsGlass(
            isEnabled: isGlassEnabled, reduceTransparency: reduceTransparency, increaseContrast: increaseContrast)
        {
            self = .glass
        } else {
            self = increaseContrast ? .highContrast : .frost
        }
    }
}
