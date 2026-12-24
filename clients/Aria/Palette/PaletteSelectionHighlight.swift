import SwiftUI

private struct SelectedRowKey: PreferenceKey {
    static var defaultValue: Anchor<CGRect>? { nil }

    static func reduce(value: inout Anchor<CGRect>?, nextValue: () -> Anchor<CGRect>?) {
        value = value ?? nextValue()
    }
}

extension View {
    func reportsSelectedRow(_ isSelected: Bool) -> some View {
        anchorPreference(key: SelectedRowKey.self, value: .bounds) { isSelected ? $0 : nil }
    }

    /// Animating the highlight makes it lag behind repeated arrow keys.
    /// Apply the highlight outside the fade mask so the glass stays visible.
    func paletteSelectionHighlight() -> some View {
        backgroundPreferenceValue(SelectedRowKey.self) { PaletteSelectionHighlight(row: $0) }
    }
}

private struct PaletteSelectionHighlight: View {
    private static let gap = PaletteBarMetrics.listInset / 2

    let row: Anchor<CGRect>?
    @Environment(\.paletteGround) private var ground

    var body: some View {
        GeometryReader { proxy in
            if let row {
                let row = proxy[row]
                let shown = row.intersection(
                    CGRect(origin: .zero, size: proxy.size).insetBy(dx: 0, dy: Self.gap))
                if shown.height >= PaneMetrics.innerRadius * 2 {
                    highlight
                        .frame(width: shown.width, height: shown.height)
                        .offset(x: shown.minX, y: shown.minY)
                }
            }
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }

    @ViewBuilder
    private var highlight: some View {
        if ground == .glass {
            GlassRow()
                .overlay { LitSelection(surface: .glassRow) }
        } else {
            Color.clear.selectionFill(true)
        }
    }
}
