import SwiftUI

struct GlassStyle {
    struct Shadow {
        let y: CGFloat
        let blur: CGFloat
        var spread: CGFloat = 0
        let color: Color

        static let none = Shadow(y: 0, blur: 0, color: .clear)

        /// CSS gives a blur as twice the Gaussian's radius.
        var radius: CGFloat { blur / 2 }
    }

    let coreLight: Float
    let contrastCurve: [Double]
    let contrastBlend: String
    let fill: NSColor
    let ink: Color
    let dimInk: Color
    /// A look without a text shadow uses `Shadow.none`, so the label keeps one
    /// shape across a switch.
    let textShadows: (tight: Shadow, wide: Shadow)
    let markLight: Double
    let markSaturation: Double
    /// The opacity of each of `shadows`, in order.
    let shadowAlphas: [Float]
    /// The rim's gradient at its top, middle and bottom.
    let rimStops: [NSColor]
    let rimTopLeft: CGFloat
    let rimBottomRight: CGFloat

    /// The far and the near drop shadow, as CSS box-shadow.
    static let shadows = [
        Shadow(y: 10, blur: 26, spread: -12, color: .black), Shadow(y: 2, blur: 6, spread: -2, color: .black),
    ]
    static let shadowBelow = shadows.map { $0.y + $0.spread + $0.blur }.max() ?? 0
    static let shadowAbove = shadows.map { -$0.y + $0.spread + $0.blur }.max() ?? 0
    static let shadowBeside = shadows.map { $0.spread + $0.blur }.max() ?? 0
    static let rimWidth: CGFloat = 1.2
    static let crossfade: TimeInterval = 0.25

    // The contrast curves bring the core to what the label's ink needs for 4.5:1.
    // Bright: a black core lifts to 0.36, and the white fill takes it to the
    // 0.5 dark ink needs. The lift fades as the core nears white.
    // Dark: a core of 0.6, the brightest it gets, comes down to the 0.46
    // light ink needs. A dark core stays as it is.
    static let bright = GlassStyle(
        coreLight: 1.15,
        contrastCurve: [0.36, 0, 0, 0],
        contrastBlend: "plusL",
        fill: NSColor.white.withAlphaComponent(0.22),
        ink: .black.opacity(0.85),
        dimInk: .black.opacity(0.45),
        textShadows: (.none, Shadow(y: 0, blur: 8, color: .white.opacity(0.6))),
        markLight: 0.7,
        markSaturation: 1.6,
        shadowAlphas: [0.35, 0.18],
        rimStops: [
            NSColor.white.withAlphaComponent(0.7), NSColor.white.withAlphaComponent(0.2),
            NSColor.black.withAlphaComponent(0.14),
        ],
        rimTopLeft: 1,
        rimBottomRight: 0
    )

    static let dark = GlassStyle(
        coreLight: 0.6,
        contrastCurve: [1, 1, 1, 0.35],
        contrastBlend: "plusD",
        fill: NSColor(srgbRed: 6 / 255, green: 8 / 255, blue: 12 / 255, alpha: 0.1),
        ink: OverlayStyle.ink,
        dimInk: OverlayStyle.dimInk,
        textShadows: (
            Shadow(y: 1, blur: 2, color: .black.opacity(0.55)), Shadow(y: 0, blur: 10, color: .black.opacity(0.3))
        ),
        markLight: 1,
        markSaturation: 1,
        shadowAlphas: [0.55, 0.25],
        rimStops: [
            NSColor.white.withAlphaComponent(0.42), NSColor.white.withAlphaComponent(0.08),
            NSColor.white.withAlphaComponent(0.24),
        ],
        rimTopLeft: 0.95,
        rimBottomRight: 0.55
    )

    static func of(_ look: GlassLook) -> GlassStyle {
        look == .bright ? bright : dark
    }

    static func dimInk(on look: GlassLook?) -> Color {
        look.map { of($0).dimInk } ?? OverlayStyle.dimInk
    }

    /// Applies at once when a pill opens, and fades a switch. `done` runs once
    /// the fade ends.
    @MainActor static func change(from old: GlassLook?, _ apply: () -> Void, done: (() -> Void)? = nil) {
        CATransaction.begin()
        CATransaction.setDisableActions(old == nil)
        CATransaction.setAnimationDuration(crossfade)
        CATransaction.setCompletionBlock(done)
        apply()
        CATransaction.commit()
    }
}
