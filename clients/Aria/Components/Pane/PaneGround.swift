import SwiftUI

extension NSAppearance {
    var paneScheme: ColorScheme {
        bestMatch(from: [.aqua, .darkAqua]) == .darkAqua ? .dark : .light
    }
}

extension EnvironmentValues {
    @Entry fileprivate(set) var paneGround = PaneGround.frost
}

extension View {
    func paneGround(_ ground: PaneGround) -> some View {
        environment(\.paneGround, ground).environment(\.usesStrongInk, ground == .highContrast)
    }
}

enum PaneGround {
    case glass
    case frost
    case highContrast

    static func tint(for scheme: ColorScheme) -> Color {
        scheme == .light ? .white.opacity(0.76) : BrandColor.deep.color.opacity(0.6)
    }

    @MainActor static var current: PaneGround {
        let workspace = NSWorkspace.shared
        let choice = UserDefaults.standard.object(forKey: GlassSetting.enabledKey) as? Bool
        return PaneGround(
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
