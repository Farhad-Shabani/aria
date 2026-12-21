import AppKit

final class GlassUnderView: NSView {
    private struct Core {
        let look: GlassLook
        let core: CALayer
        let contrast: CALayer

        var layers: [CALayer] { [core, contrast] }
    }

    private let shadows = CALayer()
    private let shadowCut = CAShapeLayer()
    private let shadowCasters = GlassStyle.shadows.map { _ in CALayer() }
    private let lens = CALayer()
    /// Unfiltered and unmasked, so its brightness is the backdrop's own.
    private let gauge: CALayer
    private let bent: CALayer
    /// One per look, so a switch crossfades. The one not shown is hidden,
    /// so the window server doesn't filter it.
    private let cores: [Core]
    private let fill = CALayer()
    private let brightness: BackdropBrightness
    private var look: GlassLook?
    private var meshWidth: CGFloat?
    private var featherKey: (height: CGFloat, scale: CGFloat)?

    init(onBrightness: @escaping @MainActor @Sendable (Double) -> Void) {
        let group = UUID().uuidString
        gauge = WindowServerGlass.makeBackdrop(group: group)
        bent = WindowServerGlass.makeBackdrop(group: group)
        cores = [GlassLook.dark, .bright].map {
            Core(
                look: $0, core: WindowServerGlass.makeBackdrop(group: group),
                contrast: WindowServerGlass.makeBackdrop(group: group))
        }
        brightness = BackdropBrightness(onChange: onBrightness)
        super.init(frame: .zero)
        wantsLayer = true
        layer?.masksToBounds = false

        for (caster, shadow) in zip(shadowCasters, GlassStyle.shadows) {
            caster.shadowColor = NSColor(shadow.color).cgColor
            caster.shadowRadius = shadow.radius
            caster.shadowOffset = CGSize(width: 0, height: shadow.y)
            shadows.addSublayer(caster)
        }
        shadowCut.fillRule = .evenOdd
        shadows.mask = shadowCut

        lens.masksToBounds = true
        WindowServerGlass.trackBrightness(of: gauge, delegate: brightness)
        lens.addSublayer(gauge)
        WindowServerGlass.setFilters([.blur(radius: GlassLens.edgeBlur), .saturate(1.3)], on: bent)
        lens.addSublayer(bent)
        for core in cores {
            core.contrast.compositingFilter = GlassStyle.of(core.look).contrastBlend
            for layer in core.layers {
                layer.mask = CALayer()
                lens.addSublayer(layer)
            }
        }
        layer?.addSublayer(shadows)
        layer?.addSublayer(lens)
        layer?.addSublayer(fill)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    override var isFlipped: Bool { true }

    func apply(_ look: GlassLook) {
        guard look != self.look else { return }
        let style = GlassStyle.of(look)
        GlassStyle.change(from: self.look) {
            for core in cores {
                for layer in core.layers {
                    layer.isHidden = false
                    layer.opacity = core.look == look ? 1 : 0
                }
            }
            fill.backgroundColor = style.fill.cgColor
            for (caster, alpha) in zip(shadowCasters, style.shadowAlphas) {
                caster.shadowOpacity = alpha
            }
        } done: { [weak self] in
            // A later switch may have started; it hides what it fades out.
            guard let self, self.look == look else { return }
            for layer in cores.filter({ $0.look != look }).flatMap(\.layers) {
                layer.isHidden = true
            }
        }
        self.look = look
    }

    override func layout() {
        super.layout()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        defer { CATransaction.commit() }
        let bounds = bounds
        let coreLayers = cores.flatMap(\.layers)
        for layer in [shadows, shadowCut, lens, gauge, bent, fill] + shadowCasters + coreLayers
            + coreLayers.compactMap(\.mask)
        {
            layer.frame = bounds
        }
        lens.cornerRadius = bounds.height / 2
        fill.cornerRadius = bounds.height / 2
        guard bounds.height > 0, bounds.width >= bounds.height else { return }

        let lensShape = GlassLens(height: bounds.height)
        if meshWidth != bounds.width {
            meshWidth = bounds.width
            WindowServerGlass.setMesh(lensShape.mesh(width: bounds.width), on: bent)
        }
        layOutCores(lensShape)

        for (caster, shadow) in zip(shadowCasters, GlassStyle.shadows) {
            caster.shadowPath = .capsule(in: bounds.insetBy(dx: -shadow.spread, dy: -shadow.spread))
        }
        // The capsule is cut out, so the shadows show only outside the glass,
        // as CSS box-shadow does.
        let room = max(GlassStyle.shadowBelow, GlassStyle.shadowAbove) * 2
        let cut = CGMutablePath()
        cut.addRect(bounds.insetBy(dx: -room, dy: -room))
        cut.addPath(.capsule(in: bounds))
        shadowCut.path = cut
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        featherKey = nil
        needsLayout = true
    }

    private func layOutCores(_ lensShape: GlassLens) {
        let scale = window?.backingScaleFactor ?? 2
        let height = bounds.height
        if let featherKey, featherKey.height == height, featherKey.scale == scale { return }
        featherKey = (height, scale)
        let feather = lensShape.feather(scale: scale)
        let pixels = feather.alpha.flatMap { [$0, $0, $0, $0] }
        guard let provider = CGDataProvider(data: Data(pixels) as CFData),
            let image = CGImage(
                width: feather.width, height: feather.height, bitsPerComponent: 8, bitsPerPixel: 32,
                bytesPerRow: feather.width * 4,
                space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
                bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue), provider: provider,
                decode: nil, shouldInterpolate: true, intent: .defaultIntent)
        else { return }
        let middle = CGRect(x: lensShape.radius / (height + 1), y: 0, width: 1 / (height + 1), height: 1)
        let blur = WindowServerGlass.Filter.blur(radius: lensShape.coreBlur)
        for core in cores {
            for mask in core.layers.compactMap(\.mask) {
                mask.contents = image
                mask.contentsScale = scale
                mask.contentsCenter = middle
            }
            let style = GlassStyle.of(core.look)
            WindowServerGlass.setFilters([blur, .light(style.coreLight), .saturate(1.4)], on: core.core)
            WindowServerGlass.setFilters(
                [blur, .light(style.coreLight), .brightnessCurve(style.contrastCurve)], on: core.contrast)
        }
    }
}
