import Foundation

struct PaneLayout: Equatable, Sendable {
    /// How far above the screen's middle the panes sit, as Spotlight does. It is a share of the
    /// space above them when centered.
    private static let lift: CGFloat = 0.35

    let size: CGSize
    let gap: CGFloat
    /// Half the bar's height, since the bar is a capsule.
    let radius: CGFloat

    var barHeight: CGFloat { radius * 2 }

    static let palette = PaneLayout(size: CGSize(width: 760, height: 480), gap: 8, radius: PaneMetrics.radius)
    static let call = PaneLayout(size: CGSize(width: 360, height: 460), gap: 6, radius: 19)

    /// The y-axis points down.
    func frames(in bounds: CGRect) -> (bar: CGRect, page: CGRect) {
        let (bar, rest) = bounds.divided(atDistance: barHeight, from: .minYEdge)
        return (bar, rest.divided(atDistance: gap, from: .minYEdge).remainder)
    }

    /// The y-axis points up.
    func centered(in screen: CGRect) -> CGRect {
        let spare = screen.height - size.height
        let origin = CGPoint(
            x: screen.midX - size.width / 2, y: screen.minY + spare / 2 + spare * Self.lift / 2)
        return CGRect(origin: origin, size: size)
    }
}
