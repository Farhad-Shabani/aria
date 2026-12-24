import SwiftUI

final class PalettePanesView: NSView {
    private static let fieldBlur: CGFloat = 16
    private static let pageBlur: CGFloat = 34

    var ground = PaletteGround.current {
        didSet { if ground != oldValue { makePanes() } }
    }
    private var field = NSView()
    private var page = NSView()
    private let rims = [CALayer(), CALayer()]

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        for rim in rims {
            rim.borderWidth = 1
            rim.borderColor = NSColor.white.withAlphaComponent(0.1).cgColor
            rim.cornerRadius = PaneMetrics.radius
            rim.zPosition = 1
            layer?.addSublayer(rim)
        }
        makePanes()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        makePanes()
    }

    override func layout() {
        super.layout()
        (field.frame, page.frame) = Self.frames(in: bounds)
        for (rim, pane) in zip(rims, [field, page]) { rim.frame = pane.frame }
    }

    /// The y-axis points down.
    static func frames(in bounds: CGRect) -> (field: CGRect, page: CGRect) {
        let (field, rest) = bounds.divided(atDistance: PaletteBarMetrics.headerHeight, from: .minYEdge)
        return (field, rest.divided(atDistance: PaletteBarMetrics.paneGap, from: .minYEdge).remainder)
    }

    private func makePanes() {
        for pane in subviews { pane.removeFromSuperview() }
        let scheme = effectiveAppearance.paneScheme
        if ground == .glass {
            let glass = GlassPane(scheme)
            field = GlassPaneView(blur: Self.fieldBlur, glass: glass)
            page = GlassPaneView(blur: Self.pageBlur, glass: glass)
        } else {
            let edge = BrandColor.text(in: scheme).color.opacity(ground == .highContrast ? 0.4 : 0.1)
            field = FrostPaneView(scheme: scheme, edge: edge)
            page = FrostPaneView(scheme: scheme, edge: edge)
        }
        addSubview(field)
        addSubview(page)
        needsLayout = true
    }
}

private final class FrostPaneView: NSVisualEffectView {
    private let tint = CALayer()

    init(scheme: ColorScheme, edge: Color) {
        super.init(frame: .zero)
        material = scheme == .light ? .popover : .hudWindow
        blendingMode = .behindWindow
        state = .active
        wantsLayer = true
        layer?.cornerRadius = PaneMetrics.radius
        layer?.masksToBounds = true
        layer?.borderWidth = 1
        layer?.borderColor = NSColor(edge).cgColor
        tint.backgroundColor = NSColor(PaletteGround.tint(for: scheme)).cgColor
        layer?.addSublayer(tint)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func layout() {
        super.layout()
        tint.frame = bounds
    }
}
