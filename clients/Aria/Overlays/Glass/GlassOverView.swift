import AppKit

final class GlassOverView: NSView {
    private let sheen = CALayer()
    private let rim = CALayer()
    private let ring = CAShapeLayer()
    private let rimLight = CAGradientLayer()
    private let topLeft = CAGradientLayer()
    private let bottomRight = CAGradientLayer()
    private var look: GlassLook?

    /// The rim's corner lights: their size, and how far in from each end
    /// they center.
    private static let cornerLight = CGSize(width: 64, height: 32)
    private static let cornerLightInset: CGFloat = 10

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        sheen.masksToBounds = true
        sheen.addSublayer(
            Self.radial(
                center: CGPoint(x: 0.5, y: -0.25), radii: CGSize(width: 1.2, height: 0.75), alpha: 0.2, end: 0.62))
        sheen.addSublayer(
            Self.radial(
                center: CGPoint(x: 0.5, y: 1.28), radii: CGSize(width: 0.65, height: 0.6), alpha: 0.14, end: 0.7))
        ring.fillRule = .evenOdd
        rim.mask = ring
        rimLight.locations = [0, 0.5, 1]
        for light in [topLeft, bottomRight] {
            light.type = .radial
            light.locations = [0, 0.7]
        }
        rim.addSublayer(rimLight)
        rim.addSublayer(bottomRight)
        rim.addSublayer(topLeft)
        layer?.addSublayer(sheen)
        layer?.addSublayer(rim)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    func apply(_ look: GlassLook) {
        guard look != self.look else { return }
        let style = GlassStyle.of(look)
        GlassStyle.change(from: self.look) {
            rimLight.colors = style.rimStops.map(\.cgColor)
            topLeft.colors = Self.fading(style.rimTopLeft)
            bottomRight.colors = Self.fading(style.rimBottomRight)
        }
        self.look = look
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        let bounds = bounds
        for layer in [sheen, rim, ring, rimLight, topLeft, bottomRight] + (sheen.sublayers ?? []) {
            layer.frame = bounds
        }
        sheen.cornerRadius = bounds.height / 2
        guard bounds.width > 0, bounds.height > 0 else { return }
        let path = CGMutablePath()
        path.addPath(.capsule(in: bounds))
        path.addPath(.capsule(in: bounds.insetBy(dx: GlassStyle.rimWidth, dy: GlassStyle.rimWidth)))
        ring.path = path
        let light = CGSize(
            width: Self.cornerLight.width / bounds.width, height: Self.cornerLight.height / bounds.height)
        let inset = Self.cornerLightInset / bounds.width
        topLeft.startPoint = CGPoint(x: inset, y: 0)
        topLeft.endPoint = CGPoint(x: inset + light.width, y: light.height)
        bottomRight.startPoint = CGPoint(x: 1 - inset, y: 1)
        bottomRight.endPoint = CGPoint(x: 1 - inset + light.width, y: 1 + light.height)
    }

    private static func radial(center: CGPoint, radii: CGSize, alpha: CGFloat, end: Double) -> CAGradientLayer {
        let gradient = CAGradientLayer()
        gradient.type = .radial
        gradient.startPoint = center
        gradient.endPoint = CGPoint(x: center.x + radii.width, y: center.y + radii.height)
        gradient.colors = fading(alpha)
        gradient.locations = [0, NSNumber(value: end)]
        return gradient
    }

    private static func fading(_ alpha: CGFloat) -> [CGColor] {
        [NSColor.white.withAlphaComponent(alpha).cgColor, NSColor.white.withAlphaComponent(0).cgColor]
    }
}
