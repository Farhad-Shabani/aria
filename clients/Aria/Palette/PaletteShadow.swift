import AppKit

/// A separate window avoids recalculating the pane shadows on every keystroke.
final class PaletteShadow: NSWindow {
    private static let margin: CGFloat = 36

    init() {
        let frame = NSRect(origin: .zero, size: PalettePanel.size).insetBy(dx: -Self.margin, dy: -Self.margin)
        super.init(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        isReleasedWhenClosed = false
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        ignoresMouseEvents = true
        animationBehavior = .none
        setAccessibilityElement(false)

        let surface = NSView(frame: NSRect(origin: .zero, size: frame.size))
        surface.wantsLayer = true
        surface.addSubview(
            PaletteShadowView(
                frame: surface.bounds,
                panes: PalettePanesView.frames(in: surface.bounds.insetBy(dx: Self.margin, dy: Self.margin))))
        contentView = surface
    }

    func follow(_ palette: NSRect) {
        setFrame(palette.insetBy(dx: -Self.margin, dy: -Self.margin), display: true)
    }
}

private final class PaletteShadowView: NSView {
    private static let blur: CGFloat = 8
    private static let drop: CGFloat = 4.5
    private static let rimWidth: CGFloat = 0.6

    private let dropShadow = CALayer()
    private let rim = CAShapeLayer()
    private let cut = CAShapeLayer()

    init(frame: NSRect, panes: (field: CGRect, page: CGRect)) {
        super.init(frame: frame)
        wantsLayer = true
        let shape = CGMutablePath()
        for pane in [panes.field, panes.page] { shape.addPath(.rounded(pane, radius: PaneMetrics.radius)) }

        dropShadow.shadowPath = shape
        dropShadow.shadowRadius = Self.blur
        dropShadow.shadowOffset = CGSize(width: 0, height: Self.drop)

        rim.path = shape
        rim.fillColor = nil
        // The mask cuts away the inner half of the stroke.
        rim.lineWidth = Self.rimWidth * 2

        // The shadow would show through the glass inside the panes.
        let outside = CGMutablePath()
        outside.addRect(bounds)
        outside.addPath(shape)
        cut.path = outside
        cut.fillRule = .evenOdd

        let drawing = CALayer()
        for sublayer in [dropShadow, rim] { drawing.addSublayer(sublayer) }
        for layer in [dropShadow, rim, cut, drawing] { layer.frame = bounds }
        drawing.mask = cut
        layer?.addSublayer(drawing)
        updateShadow()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        updateShadow()
    }

    private func updateShadow() {
        let light = effectiveAppearance.paneScheme == .light
        dropShadow.shadowOpacity = light ? 0.21 : 0.29
        rim.strokeColor = NSColor.black.withAlphaComponent(light ? 0.28 : 0.85).cgColor
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        guard let scale = window?.backingScaleFactor else { return }
        for shape in [rim, cut] { shape.contentsScale = scale }
    }
}
