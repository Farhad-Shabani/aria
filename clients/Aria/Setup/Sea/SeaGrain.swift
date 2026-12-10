import SwiftUI

/// Film grain over the sky, densest at the horizon. It also breaks up the
/// banding a dark gradient shows.
struct SeaGrain: View {
    /// Where the horizon glow sits, as a share of the height.
    let horizon: Double

    private static let tile = makeTile(side: 256)
    /// The strongest speck's opacity. Most sit near a third of it.
    private static let strength = 0.018

    var body: some View {
        if let tile = Self.tile {
            // One pixel of the tile per pixel of a Retina screen.
            Image(decorative: tile, scale: 2)
                .resizable(resizingMode: .tile)
                .mask {
                    LinearGradient(
                        stops: [
                            .init(color: .black.opacity(0.3), location: 0),
                            .init(color: .black, location: horizon),
                            .init(color: .black.opacity(0.55), location: 1),
                        ], startPoint: .top, endPoint: .bottom)
                }
                .allowsHitTesting(false)
                .accessibilityHidden(true)
        }
    }

    /// White and black specks in equal share, so the grain adds texture
    /// without lifting the dark. White noise is blurred once, which joins
    /// neighboring pixels into soft specks, then scaled back to a steady
    /// contrast. The blur wraps around the edges, so tiles meet without a seam.
    private static func makeTile(side: Int) -> CGImage? {
        var random = SplitMix(seed: 0xA21A)
        let count = side * side
        let noise = (0..<count).map { _ in Double(random.next() % 20_001) / 10_000 - 1 }
        var soft = [Double](repeating: 0, count: count)
        let kernel: [(Int, Int, Double)] = [
            (-1, -1, 1), (0, -1, 2), (1, -1, 1), (-1, 0, 2), (0, 0, 4), (1, 0, 2), (-1, 1, 1), (0, 1, 2), (1, 1, 1),
        ]
        for y in 0..<side {
            for x in 0..<side {
                soft[y * side + x] =
                    kernel.reduce(0) { sum, tap in
                        let column = (x + tap.0 + side) % side
                        let row = (y + tap.1 + side) % side
                        return sum + noise[row * side + column] * tap.2
                    } / 16
            }
        }
        let spread = (soft.reduce(0) { $0 + $1 * $1 } / Double(count)).squareRoot()
        var pixels = [UInt8](repeating: 0, count: count * 4)
        for index in 0..<count {
            let speck = max(-1, min(1, soft[index] / spread / 3))
            let alpha = UInt8(abs(speck) * strength * 255)
            // Premultiplied: a white speck carries its alpha in every channel, a black one only in alpha.
            let shade = speck > 0 ? alpha : 0
            pixels[index * 4] = shade
            pixels[index * 4 + 1] = shade
            pixels[index * 4 + 2] = shade
            pixels[index * 4 + 3] = alpha
        }
        guard let provider = CGDataProvider(data: Data(pixels) as CFData) else { return nil }
        return CGImage(
            width: side, height: side, bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: side * 4,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue), provider: provider,
            decode: nil, shouldInterpolate: false, intent: .defaultIntent)
    }
}

/// A seeded generator, so the grain is the same on every launch.
private struct SplitMix {
    var seed: UInt64

    mutating func next() -> UInt64 {
        seed &+= 0x9E37_79B9_7F4A_7C15
        var value = seed
        value = (value ^ (value >> 30)) &* 0xBF58_476D_1CE4_E5B9
        value = (value ^ (value >> 27)) &* 0x94D0_49BB_1331_11EB
        return value ^ (value >> 31)
    }
}
