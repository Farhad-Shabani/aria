import SwiftUI

extension NSAppearance {
    var paneScheme: ColorScheme {
        bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? .dark : .light
    }
}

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

    static func tint(for scheme: ColorScheme) -> Color {
        scheme == .light ? .white.opacity(0.76) : BrandColor.deep.color.opacity(0.6)
    }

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
