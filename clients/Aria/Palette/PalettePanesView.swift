import SwiftUI

/// What the palette's text sits on: a capsule for the search field or a page's
/// title, and a pane under it for the rest.
final class PalettePanesView: NSView {
    private static let fieldBlur: CGFloat = 16
    /// Wide enough that no letters behind the page's small text show.
    private static let pageBlur: CGFloat = 34

    var ground = PaletteGround.current {
        didSet { if ground != oldValue { makePanes() } }
    }
    private var field = NSView()
    private var page = NSView()
    /// The light line the system draws inside the edge of a window with its shadow.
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

    override func layout() {
        super.layout()
        (field.frame, page.frame) = Self.frames(in: bounds)
        for (rim, pane) in zip(rims, [field, page]) { rim.frame = pane.frame }
    }

    /// With y down.
    static func frames(in bounds: CGRect) -> (field: CGRect, page: CGRect) {
        let (field, rest) = bounds.divided(atDistance: PaletteBarMetrics.headerHeight, from: .minYEdge)
        return (field, rest.divided(atDistance: PaletteBarMetrics.paneGap, from: .minYEdge).remainder)
    }

    private func makePanes() {
        for pane in subviews { pane.removeFromSuperview() }
        if ground == .glass {
            field = GlassPaneView(blur: Self.fieldBlur)
            page = GlassPaneView(blur: Self.pageBlur)
        } else {
            let edge = ground == .highContrast ? BrandColor.ink.color.opacity(0.4) : BrandColor.hairline
            field = FrostPaneView(edge: edge)
            page = FrostPaneView(edge: edge)
        }
        addSubview(field)
        addSubview(page)
        needsLayout = true
    }
}

private final class FrostPaneView: NSVisualEffectView {
    private let dim = CALayer()

    init(edge: Color) {
        super.init(frame: .zero)
        material = .hudWindow
        blendingMode = .behindWindow
        state = .active
        wantsLayer = true
        layer?.cornerRadius = PaneMetrics.radius
        layer?.masksToBounds = true
        layer?.borderWidth = 1
        layer?.borderColor = NSColor(edge).cgColor
        dim.backgroundColor = NSColor(PaletteGround.night).cgColor
        layer?.addSublayer(dim)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override func layout() {
        super.layout()
        dim.frame = bounds
    }
}
