import SwiftUI

extension View {
    func selectionFill(_ isSelected: Bool) -> some View {
        environment(\.isOnPaneHighlight, isSelected)
            .background { if isSelected { SelectionFill() } }
    }
}

private struct SelectionFill: View {
    @Environment(\.paletteGround) private var ground

    var body: some View {
        if ground == .glass {
            LitSelection(surface: .pane)
        } else {
            RoundedRectangle.pane(radius: PaneMetrics.innerRadius).fill(PaneInk.selection)
        }
    }
}

struct LitSelection: View {
    enum Surface {
        case pane
        case glassRow

        func light(in scheme: ColorScheme) -> (top: Double, bottom: Double) {
            switch (self, scheme) {
            case (.pane, .light): (0.95, 0.6)
            case (.glassRow, .light): (0.75, 0.1)
            // Fainter, since the row's glass is already the brighter one.
            case (.glassRow, _): (0.085, 0.045)
            case (.pane, _): (0.12, 0.05)
            }
        }
    }

    let surface: Surface
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        let light = surface.light(in: scheme)
        // White on white glass needs a shadow to show. A glass row casts its own.
        let castsShadow = scheme == .light && surface == .pane
        RoundedRectangle.pane(radius: PaneMetrics.innerRadius)
            .fill(
                LinearGradient(
                    colors: [.white.opacity(light.top), .white.opacity(light.bottom)], startPoint: .top,
                    endPoint: .bottom
                )
                .shadow(.inner(color: .black.opacity(scheme == .light ? 0.2 : 0), radius: 2.5))
            )
            .shadow(color: .black.opacity(castsShadow ? 0.18 : 0), radius: 4, y: 2)
            .overlay { scheme == .light ? LitEdge.pearlRow : .row }
    }
}
