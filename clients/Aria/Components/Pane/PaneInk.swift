import SwiftUI

extension EnvironmentValues {
    /// A selected row or block needs more contrast than its pane.
    @Entry var isOnPaneHighlight = false
    @Entry var usesStrongInk = false
}

struct PaneInk: ShapeStyle {
    private let share: Double
    private let onHighlight: Double
    /// The least it gets when strong.
    private let strong: Double

    static let text = PaneInk(share: 1, onHighlight: 1, strong: 1)
    static let dim = PaneInk(share: 0.76, onHighlight: 0.92, strong: 0.85)
    static let placeholder = PaneInk(share: 0.76, onHighlight: 0.84, strong: 0.85)
    static let onChip = PaneInk(share: 0.92, onHighlight: 1, strong: 1)
    static let mark = PaneInk(share: 0.5, onHighlight: 0.5, strong: 0.7)

    static let chip = PaneInk(share: 0.1, onHighlight: 0.1, strong: 0.2)
    static let selection = PaneInk(share: 0.14, onHighlight: 0.14, strong: 0.3)

    func resolve(in environment: EnvironmentValues) -> Color {
        let share = environment.isOnPaneHighlight ? onHighlight : share
        let isStrong = environment.usesStrongInk || environment.colorSchemeContrast == .increased
        return BrandColor.text(in: environment.colorScheme).color.opacity(isStrong ? max(share, strong) : share)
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
    /// Not around a form or its controls: macOS draws their subtitles, dividers
    /// and buttons from the style around them, and ink washes those out.
    ///
    /// A `Text` that styles itself `.secondary` draws `text` at half strength, too
    /// faint to read here. Give it `PaneInk.dim`, or style the view around it.
    func paneInk() -> some View {
        foregroundStyle(PaneInk.text, PaneInk.dim, PaneInk.mark)
    }
}
