import SwiftUI

extension EnvironmentValues {
    @Entry var isOnPaneHighlight = false
    @Entry var usesStrongInk = false

    var needsStrongInk: Bool { usesStrongInk || colorSchemeContrast == .increased }
}

struct PaneInk: ShapeStyle {
    private let share: Double
    private let onHighlight: Double
    private let strong: Double

    static let text = PaneInk(share: 1, onHighlight: 1, strong: 1)
    static let dim = PaneInk(share: 0.76, onHighlight: 0.92, strong: 0.85)
    static let placeholder = PaneInk(share: 0.76, onHighlight: 0.84, strong: 0.85)
    static let onChip = PaneInk(share: 0.92, onHighlight: 1, strong: 1)
    static let mark = PaneInk(share: 0.5, onHighlight: 0.5, strong: 0.7)

    static let card = PaneInk(share: 0.06, onHighlight: 0.06, strong: 0.08)
    static let chip = PaneInk(share: 0.1, onHighlight: 0.1, strong: 0.2)
    static let action = PaneInk(share: 0.18, onHighlight: 0.18, strong: 0.3)
    static let selection = PaneInk(share: 0.14, onHighlight: 0.14, strong: 0.3)

    func resolve(in environment: EnvironmentValues) -> Color {
        let share = environment.isOnPaneHighlight ? onHighlight : share
        return BrandColor.text(in: environment.colorScheme).color.opacity(
            environment.needsStrongInk ? max(share, strong) : share)
    }
}

struct PaneFailure: ShapeStyle {
    func resolve(in environment: EnvironmentValues) -> Color {
        if environment.colorScheme == .light { return Color(red: 0.4, green: 0.04, blue: 0.08) }
        return environment.isOnPaneHighlight
            ? Color(red: 1, green: 0.8, blue: 0.78) : Color(red: 1, green: 0.7, blue: 0.68)
    }
}

extension View {
    /// Applying this style to a form washes out its controls.
    /// On `Text`, `.secondary` dims the primary color instead of using `PaneInk.dim`.
    /// Apply `.secondary` to the container or use `PaneInk.dim` on the text.
    func paneInk() -> some View {
        foregroundStyle(PaneInk.text, PaneInk.dim, PaneInk.mark)
    }
}
