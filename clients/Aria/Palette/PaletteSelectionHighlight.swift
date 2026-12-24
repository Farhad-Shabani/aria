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

    /// The highlight jumps to the selected row, since a slide lags behind a held
    /// arrow key.
    ///
    /// Goes outside the page's fade, since glass can't show through a mask.
    func paletteSelectionHighlight() -> some View {
        backgroundPreferenceValue(SelectedRowKey.self) { PaletteSelectionHighlight(row: $0) }
    }
}

private struct PaletteSelectionHighlight: View {
    /// Kept between it and the pills or footer as its row scrolls out under them.
    private static let gap = PaletteBarMetrics.listInset / 2

    let row: Anchor<CGRect>?
    @Environment(\.paletteGround) private var ground

    var body: some View {
        GeometryReader { proxy in
            if let row {
                let row = proxy[row]
                let shown = row.intersection(
                    CGRect(origin: .zero, size: proxy.size).insetBy(dx: 0, dy: Self.gap))
                // Any shorter, its corners would meet.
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
                .overlay { LitSelection(light: .onGlassRow) }
        } else {
            Color.clear.selectionFill(true)
        }
    }
}
