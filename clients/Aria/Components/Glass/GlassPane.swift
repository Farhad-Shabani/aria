import SwiftUI

struct GlassPane {
    static let group = "aria.pane"
    /// Sharing `group` makes the wide blur flicker over a page that keeps changing.
    static let rimGroup = "aria.pane.rim"
    static let captureScale: CGFloat = 0.25

    let ground: Brightness
    let row: Brightness
    let rim: Brightness

    init(_ scheme: ColorScheme) {
        if scheme == .light {
            ground = Brightness(scale: 0.14, lift: 0.82, saturation: 2.6)
            row = Brightness(scale: 0.27, lift: 0.62, saturation: 2.8)
            rim = Brightness(scale: 0.38, lift: 0.5, saturation: 1.8)
        } else {
            ground = Brightness(scale: 0.23, lift: 0.03, saturation: 1.5)
            row = Brightness(scale: 0.27, lift: 0.04, saturation: 1.5)
            rim = Brightness(scale: 0.42, lift: 0.02, saturation: 1.4)
        }
    }

    struct Brightness {
        let scale: Float
        let lift: Float
        let saturation: CGFloat

        var filters: [WindowServerGlass.Filter] { [.saturate(saturation), .light(scale, lift: lift)] }
    }
}

final class GlassPaneView: NSView {
    private let radius: CGFloat
    private let capture = WindowServerGlass.makeCapture(group: GlassPane.group, scale: GlassPane.captureScale)
    private let bent = WindowServerGlass.makeBackdrop(group: GlassPane.rimGroup)
    private let core = WindowServerGlass.makeBackdrop(group: GlassPane.group, scale: GlassPane.captureScale)

    init(blur: CGFloat, glass: GlassPane, radius: CGFloat) {
        self.radius = radius
        super.init(frame: .zero)
        wantsLayer = true
        layer?.masksToBounds = true
        layer?.cornerRadius = radius
        core.mask = CALayer()
        WindowServerGlass.setFilters(
            [.blur(radius: 1.4, fillsEdges: true)] + glass.rim.filters, on: bent)
        WindowServerGlass.setFilters(
            [.blur(radius: blur, fillsEdges: true)] + glass.ground.filters, on: core)
        // The capture goes first, or the wide blur picks up the rim.
        for backdrop in [capture, bent, core] { layer?.addSublayer(backdrop) }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        for backdrop in [capture, bent, core] { backdrop.frame = bounds }
        core.mask?.frame = bounds
        guard bounds.height >= radius * 2, bounds.width >= radius * 2 else { return }

        let shape = GlassLens.pane(height: bounds.height, radius: radius)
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

    func updateNSView(_ view: GlassRowView, context: Context) {
        view.scheme = context.environment.colorScheme
    }
}

final class GlassRowView: NSView {
    private static let shadowInset: CGFloat = 4

    private let dropShadow = CALayer()
    private let backdrop = WindowServerGlass.makeBackdrop(group: GlassPane.group, scale: GlassPane.captureScale)

    var scheme: ColorScheme? {
        didSet {
            guard let scheme, scheme != oldValue else { return }
            dropShadow.shadowOpacity = scheme == .light ? 0.42 : 0.45
            WindowServerGlass.setFilters(
                [.blur(radius: 9, fillsEdges: true)] + GlassPane(scheme).row.filters, on: backdrop)
        }
    }

    init() {
        super.init(frame: .zero)
        wantsLayer = true
        layer?.masksToBounds = false
        dropShadow.shadowRadius = 6
        dropShadow.shadowOffset = CGSize(width: 0, height: 3)
        backdrop.cornerRadius = PaneMetrics.innerRadius
        backdrop.masksToBounds = true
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
        guard cast.width >= castRadius * 2, cast.height >= castRadius * 2 else { return }
        dropShadow.shadowPath = .rounded(cast, radius: castRadius)
    }
}
