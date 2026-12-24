import SwiftUI

extension EnvironmentValues {
    /// Set on a selected row or block, whose ground is lighter than its pane's.
    @Entry var isOnPaneHighlight = false
    /// Set where the window's fixed appearance hides Increase Contrast.
    @Entry var usesStrongInk = false
}

/// Brand ink at a strength that suits its ground. Over the brightest glass, text in `dim`,
/// `placeholder` or `onChip` keeps 4.5:1.
struct PaneInk: ShapeStyle {
    private let share: Double
    private let onHighlight: Double
    /// The least it gets when strong.
    private let strong: Double

    static let dim = PaneInk(share: 0.76, onHighlight: 0.92, strong: 0.85)
    static let placeholder = PaneInk(share: 0.76, onHighlight: 0.84, strong: 0.85)
    static let onChip = PaneInk(share: 0.92, onHighlight: 1, strong: 1)
    static let mark = PaneInk(share: 0.5, onHighlight: 0.5, strong: 0.7)

    static let chip = PaneInk(share: 0.1, onHighlight: 0.1, strong: 0.2)
    static let selection = PaneInk(share: 0.14, onHighlight: 0.14, strong: 0.3)

    func resolve(in environment: EnvironmentValues) -> Color {
        let share = environment.isOnPaneHighlight ? onHighlight : share
        let isStrong = environment.usesStrongInk || environment.colorSchemeContrast == .increased
        return BrandColor.ink.color.opacity(isStrong ? max(share, strong) : share)
    }
}

/// The system's red is too dark to read on bright glass.
struct PaneFailure: ShapeStyle {
    func resolve(in environment: EnvironmentValues) -> Color {
        environment.isOnPaneHighlight ? Color(red: 1, green: 0.8, blue: 0.78) : Color(red: 1, green: 0.7, blue: 0.68)
    }
}

extension View {
    /// Writes in ink, for text on a dark ground.
    ///
    /// Not around a form or its controls: macOS draws their subtitles, dividers
    /// and buttons from the style around them, and ink washes those out.
    func paneInk() -> some View {
        foregroundStyle(BrandColor.ink, PaneInk.dim, PaneInk.mark)
    }
}
