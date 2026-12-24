import SwiftUI

struct PaneLight: View {
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        PaneSheen()
            .overlay { scheme == .light ? LitEdge.pearlPane : .pane }
    }
}

struct PaneSheen: View {
    static let depth: CGFloat = 80

    @Environment(\.colorScheme) private var scheme

    static func strength(in scheme: ColorScheme) -> Double { scheme == .light ? 0.6 : 0.13 }

    var body: some View {
        GeometryReader { proxy in
            Glow(
                strength: Self.strength(in: scheme),
                size: CGSize(width: proxy.size.width * 1.6, height: Self.depth * 2)
            )
            .position(x: proxy.size.width / 2, y: 0)
        }
        .clipShape(.pane(radius: PaneMetrics.radius))
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

struct LitEdge: View {
    private let radius: CGFloat
    private let top, middle, bottom: Double
    private let middleAt: Double
    private let width: CGFloat
    /// The bright spot on the top edge.
    private let glint: Double
    private let glintSize: CGSize
    /// How far along the edge it sits, as a share of the width and at the least.
    private let glintAt: CGFloat
    private let glintInset: CGFloat
    /// Where the light leaves, at the far corner.
    private let farGlint: Double

    private static let farGlintSize = CGSize(width: 440, height: 180)

    static let pane = LitEdge(
        radius: PaneMetrics.radius, top: 0.4, middle: 0.08, bottom: 0.2, middleAt: 0.45, width: PaneMetrics.edgeWidth,
        glint: 0.95, glintSize: CGSize(width: 320, height: 110), glintAt: 0.18, glintInset: PaneMetrics.radius,
        farGlint: 0.5)
    static let row = LitEdge(
        radius: PaneMetrics.innerRadius, top: 0.22, middle: 0.05, bottom: 0.15, middleAt: 0.55, width: 1,
        glint: 0.62, glintSize: CGSize(width: 360, height: 80), glintAt: 0, glintInset: 22, farGlint: 0)
    static let pearlPane = LitEdge(
        radius: PaneMetrics.radius, top: 0.95, middle: 0.5, bottom: 0.8, middleAt: 0.45, width: PaneMetrics.edgeWidth,
        glint: 1, glintSize: CGSize(width: 320, height: 110), glintAt: 0.18, glintInset: PaneMetrics.radius,
        farGlint: 1)
    static let pearlRow = LitEdge(
        radius: PaneMetrics.innerRadius, top: 0.9, middle: 0.45, bottom: 0.85, middleAt: 0.55, width: 1,
        glint: 1, glintSize: CGSize(width: 360, height: 80), glintAt: 0, glintInset: 22, farGlint: 0)

    var body: some View {
        GeometryReader { proxy in
            let size = proxy.size
            LinearGradient(
                stops: [
                    .init(color: .white.opacity(top), location: 0),
                    .init(color: .white.opacity(middle), location: middleAt),
                    .init(color: .white.opacity(bottom), location: 1),
                ], startPoint: .top, endPoint: .bottom)
            if farGlint > 0 {
                Glow(strength: farGlint, size: Self.farGlintSize)
                    .position(x: size.width - radius, y: size.height)
            }
            Glow(strength: glint, size: glintSize)
                .position(x: max(glintInset, size.width * glintAt), y: 0)
        }
        .mask { RoundedRectangle.pane(radius: radius).strokeBorder(lineWidth: width) }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}

struct Glow: View {
    /// Where it ends, as a share of its half-size.
    static let reach = 0.72

    let strength: Double
    let size: CGSize

    var body: some View {
        EllipticalGradient(
            stops: [
                .init(color: .white.opacity(strength), location: 0),
                .init(color: .white.opacity(0), location: Self.reach),
            ], center: .center, startRadiusFraction: 0, endRadiusFraction: 0.5
        )
        .frame(width: size.width, height: size.height)
    }
}
