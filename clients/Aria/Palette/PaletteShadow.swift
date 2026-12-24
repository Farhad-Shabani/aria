import AppKit

/// The palette's shadow, drawn once in a window behind it.
///
/// The system's own follows a window's shape. Around two panes the window server works it out again
/// on every change, which took more than the glass on each key typed.
final class PaletteShadow: NSWindow {
    /// Room for the blur below, where it reaches furthest.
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

/// Matches the system's shadow, as measured on macOS 27.
private final class PaletteShadowView: NSView {
    private static let blur: CGFloat = 8
    private static let drop: CGFloat = 4.5
    private static let opacity: Float = 0.29
    private static let rimWidth: CGFloat = 0.6
    private static let rimOpacity: CGFloat = 0.85

    private let rim = CAShapeLayer()
    private let cut = CAShapeLayer()

    init(frame: NSRect, panes: (field: CGRect, page: CGRect)) {
        super.init(frame: frame)
        wantsLayer = true
        let shape = CGMutablePath()
        for pane in [panes.field, panes.page] { shape.addPath(.rounded(pane, radius: PaneMetrics.radius)) }

        let shadow = CALayer()
        shadow.shadowPath = shape
        shadow.shadowRadius = Self.blur
        shadow.shadowOffset = CGSize(width: 0, height: Self.drop)
        shadow.shadowOpacity = Self.opacity

        rim.path = shape
        rim.fillColor = nil
        rim.strokeColor = NSColor.black.withAlphaComponent(Self.rimOpacity).cgColor
        // Half of it falls inside the panes, where it's cut out.
        rim.lineWidth = Self.rimWidth * 2

        // The glass shows what's behind it, so nothing may be drawn there.
        let outside = CGMutablePath()
        outside.addRect(bounds)
        outside.addPath(shape)
        cut.path = outside
        cut.fillRule = .evenOdd

        let drawing = CALayer()
        for sublayer in [shadow, rim] { drawing.addSublayer(sublayer) }
        for layer in [shadow, rim, cut, drawing] { layer.frame = bounds }
        drawing.mask = cut
        layer?.addSublayer(drawing)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        guard let scale = window?.backingScaleFactor else { return }
        for shape in [rim, cut] { shape.contentsScale = scale }
    }
}
