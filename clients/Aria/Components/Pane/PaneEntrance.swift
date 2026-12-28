import AppKit

@MainActor
struct PaneEntrance {
    static let settle = PaneEntrance(scale: CGSize(width: 0.975, height: 0.975), rise: 6) {
        CGPoint(x: $0.bounds.midX, y: $0.bounds.midY)
    }
    static let unfold = PaneEntrance(scale: CGSize(width: 0.72, height: 0.576), rise: 0) {
        CGPoint(x: $0.bounds.maxX, y: $0.isFlipped ? $0.bounds.minY : $0.bounds.maxY)
    }

    private static let duration: TimeInterval = 0.26

    let scale: CGSize
    let rise: CGFloat
    let anchor: (NSView) -> CGPoint

    func play(on views: [NSView?]) {
        guard !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion else { return }
        for case let view? in views { view.layer?.add(animation(of: view), forKey: "entrance") }
    }

    private func animation(of view: NSView) -> CAAnimation {
        let anchor = anchor(view)
        var start = CATransform3DMakeTranslation(anchor.x, anchor.y - rise, 0)
        start = CATransform3DScale(start, scale.width, scale.height, 1)
        let grow = CABasicAnimation(keyPath: "sublayerTransform")
        grow.fromValue = CATransform3DTranslate(start, -anchor.x, -anchor.y, 0)
        let appear = CABasicAnimation(keyPath: "opacity")
        appear.fromValue = 0
        let entrance = CAAnimationGroup()
        entrance.animations = [grow, appear]
        entrance.duration = Self.duration
        entrance.timingFunction = CAMediaTimingFunction(controlPoints: 0.2, 0.9, 0.25, 1)
        return entrance
    }
}
