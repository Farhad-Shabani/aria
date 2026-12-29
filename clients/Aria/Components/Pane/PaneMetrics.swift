import SwiftUI

enum PaneMetrics {
    static let radius: CGFloat = 25
    static let inset: CGFloat = 10
    static let rowPadding: CGFloat = 10
    static let contentInset = inset + rowPadding
    static let innerRadius = radius - inset
    static let edgeWidth: CGFloat = 1.2
    static let pillHeight: CGFloat = 22
}

extension Shape where Self == RoundedRectangle {
    /// Circular corners follow the glass layer's outline.
    static func pane(radius: CGFloat) -> RoundedRectangle {
        RoundedRectangle(cornerRadius: radius, style: .circular)
    }
}
