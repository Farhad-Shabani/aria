import SwiftUI

enum PaneMetrics {
    static let radius: CGFloat = 25
    /// Between a pane's edge and a row or pill beside it.
    static let inset: CGFloat = 10
    /// Curves what sits at the inset alongside the pane's corner.
    static let innerRadius = radius - inset
    static let edgeWidth: CGFloat = 1.2
}

extension Shape where Self == RoundedRectangle {
    /// Circular, as a glass layer's corners are, so an edge drawn along one follows it.
    static func pane(radius: CGFloat) -> RoundedRectangle {
        RoundedRectangle(cornerRadius: radius, style: .circular)
    }
}
