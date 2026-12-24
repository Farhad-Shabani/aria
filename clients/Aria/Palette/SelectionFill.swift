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
            LitSelection(light: .onPane)
        } else {
            RoundedRectangle.pane(radius: PaneMetrics.innerRadius).fill(PaneInk.selection)
        }
    }
}

struct LitSelection: View {
    struct Light {
        let top, bottom: Double

        static let onPane = Light(top: 0.12, bottom: 0.05)
        /// Fainter, since the row's glass is already the brighter one.
        static let onGlassRow = Light(top: 0.085, bottom: 0.045)
    }

    let light: Light

    var body: some View {
        RoundedRectangle.pane(radius: PaneMetrics.innerRadius)
            .fill(
                LinearGradient(
                    colors: [.white.opacity(light.top), .white.opacity(light.bottom)], startPoint: .top,
                    endPoint: .bottom)
            )
            .overlay { LitEdge.row }
    }
}
