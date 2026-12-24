import SwiftUI

/// Smoked glass for a surface full of small text. It stays dark over any
/// backdrop, so unlike the pill it needs no second look.
enum GlassPane {
    /// Surfaces of one window share a capture of what's behind it, so none
    /// shows another through itself.
    static let group = "aria.pane"

    static let ground = Brightness(scale: 0.23, lift: 0.03)
    static let clearerGround = Brightness(scale: 0.27, lift: 0.04)
    static let rim = Brightness(scale: 0.42, lift: 0.02)

    struct Brightness {
        let scale: Float
        let lift: Float

        var filter: WindowServerGlass.Filter { .light(scale, lift: lift) }
    }
}

final class GlassPaneView: NSView {
    private static let radius = PaneMetrics.radius

    private let bent = WindowServerGlass.makeBackdrop(group: GlassPane.group)
    private let core = WindowServerGlass.makeBackdrop(group: GlassPane.group)

    init(blur: CGFloat) {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.masksToBounds = true
        layer?.cornerRadius = Self.radius
        core.mask = CALayer()
        WindowServerGlass.setFilters(
            [.blur(radius: 1.4, fillsEdges: true), .saturate(1.4), GlassPane.rim.filter], on: bent)
        WindowServerGlass.setFilters(
            [.blur(radius: blur, fillsEdges: true), .saturate(1.5), GlassPane.ground.filter], on: core)
        for backdrop in [bent, core] { layer?.addSublayer(backdrop) }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        for backdrop in [bent, core] { backdrop.frame = bounds }
        core.mask?.frame = bounds
        guard bounds.height >= Self.radius * 2, bounds.width >= Self.radius * 2 else { return }

        let shape = GlassLens.pane(height: bounds.height, radius: Self.radius)
        WindowServerGlass.setMesh(shape.mesh(width: bounds.width), on: bent)
        let scale = window?.backingScaleFactor ?? 2
        core.mask?.contents = shape.featherImage(scale: scale)
        core.mask?.contentsScale = scale
        core.mask?.contentsCenter = shape.stretch
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        needsLayout = true
    }
}

struct GlassRow: NSViewRepresentable {
    func makeNSView(context: Context) -> GlassRowView { GlassRowView() }

    func updateNSView(_ view: GlassRowView, context: Context) {}
}

final class GlassRowView: NSView {
    /// How far the shadow draws in, so it shows only below the row.
    private static let shadowInset: CGFloat = 4

    private let dropShadow = CALayer()
    private let backdrop = WindowServerGlass.makeBackdrop(group: GlassPane.group)

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.masksToBounds = false
        dropShadow.shadowOpacity = 0.45
        dropShadow.shadowRadius = 6
        dropShadow.shadowOffset = CGSize(width: 0, height: 3)
        backdrop.cornerRadius = PaneMetrics.innerRadius
        backdrop.masksToBounds = true
        WindowServerGlass.setFilters(
            [.blur(radius: 9, fillsEdges: true), .saturate(1.5), GlassPane.clearerGround.filter], on: backdrop)
        for sublayer in [dropShadow, backdrop] { layer?.addSublayer(sublayer) }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        for sublayer in [dropShadow, backdrop] { sublayer.frame = bounds }
        let cast = bounds.insetBy(dx: Self.shadowInset, dy: Self.shadowInset)
        let castRadius = PaneMetrics.innerRadius - Self.shadowInset
        // A path can't round corners wider than itself.
        guard cast.width >= castRadius * 2, cast.height >= castRadius * 2 else { return }
        dropShadow.shadowPath = .rounded(cast, radius: castRadius)
    }
}
