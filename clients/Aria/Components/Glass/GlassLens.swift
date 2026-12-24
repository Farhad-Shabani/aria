import CoreGraphics
import Foundation

struct GlassLens {
    let height: CGFloat
    let radius: CGFloat
    /// How far in from the rim the bend reaches. No deeper than `radius`.
    let bezel: CGFloat
    /// How far in the rim itself reads from.
    let bend: CGFloat
    /// The blurred core fades in between these depths, so the rim stays clear.
    let featherFrom: CGFloat
    let featherTo: CGFloat
    private let cells: Cells

    private enum Cells {
        /// Vertices sit densely across the round ends, where the bend changes fastest. The straight
        /// middle bends only up and down, so one cell spans it at any width.
        case everywhere
        /// Rings around the rim. The window server redraws every cell when anything over the glass
        /// changes, so covering a whole pane in small cells makes typing stutter.
        case rim
    }

    /// Where a layer reads a point from and where it draws it, as fractions
    /// of the layer's size.
    struct Vertex {
        var from: CGPoint
        var to: CGPoint
    }

    struct Mesh {
        let columns: Int
        let rows: Int
        /// Row by row, `columns` to a row.
        let vertices: [Vertex]
    }

    /// How far inside the rounded edge a point lies, negative outside and
    /// never more than `radius`, and the unit direction out toward the edge.
    /// At the full depth there is no direction.
    func depth(of point: CGPoint, in size: CGSize) -> (depth: CGFloat, out: CGVector) {
        let x = point.x - min(max(point.x, radius), size.width - radius)
        let y = point.y - min(max(point.y, radius), size.height - radius)
        let length = hypot(x, y)
        return (radius - length, length > 0 ? CGVector(dx: x / length, dy: y / length) : .zero)
    }

    func mesh(width: CGFloat) -> Mesh {
        switch cells {
        case .everywhere: fullMesh(width: width)
        case .rim: rimMesh(width: width)
        }
    }

    private func fullMesh(width: CGFloat) -> Mesh {
        let size = CGSize(width: max(width, height), height: height)
        let steps = Int(radius.rounded(.up))
        let cap = (0...steps).map { radius * CGFloat($0) / CGFloat(steps) }
        let xs = cap + cap.map { size.width - radius + $0 }
        let rows = Int((height * 2).rounded(.up)) + 1
        var vertices: [Vertex] = []
        vertices.reserveCapacity(xs.count * rows)
        for row in 0..<rows {
            for x in xs {
                vertices.append(
                    vertex(at: CGPoint(x: x, y: height * CGFloat(row) / CGFloat(rows - 1)), in: size))
            }
        }
        return Mesh(columns: xs.count, rows: rows, vertices: vertices)
    }

    private func rimMesh(width: CGFloat) -> Mesh {
        let size = CGSize(width: width, height: height)
        let arcSteps = 6
        // Starts outside the edge, so a cell's straight side can't cut inside the curve.
        let depths = [-1, 0, bezel * 0.25, bezel * 0.5, bezel * 0.75, bezel]
        let centers = [
            CGPoint(x: radius, y: radius), CGPoint(x: width - radius, y: radius),
            CGPoint(x: width - radius, y: height - radius), CGPoint(x: radius, y: height - radius),
        ]
        // Clockwise from the left edge's top.
        var spokes: [(center: CGPoint, angle: CGFloat)] = []
        for (corner, center) in centers.enumerated() {
            for step in 0...arcSteps {
                spokes.append((center, .pi * (1 + CGFloat(corner) / 2 + CGFloat(step) / CGFloat(arcSteps * 2))))
            }
        }
        spokes.append(spokes[0])
        let vertices = depths.flatMap { depth in
            spokes.map { center, angle in
                vertex(
                    at: CGPoint(
                        x: center.x + cos(angle) * (radius - depth), y: center.y + sin(angle) * (radius - depth)),
                    in: size)
            }
        }
        return Mesh(columns: spokes.count, rows: depths.count, vertices: vertices)
    }

    private func vertex(at point: CGPoint, in size: CGSize) -> Vertex {
        let (depth, out) = depth(of: point, in: size)
        var from = point
        if depth < bezel {
            // Left to grow past 1 outside the edge, so a cell that straddles it
            // keeps the bend's slope up to it.
            let k = 1 - depth / bezel
            from.x -= out.dx * k * k * bend
            from.y -= out.dy * k * k * bend
        }
        return Vertex(
            from: CGPoint(x: from.x / size.width, y: from.y / height),
            to: CGPoint(x: point.x / size.width, y: point.y / height))
    }

    /// The core's alpha, row by row from the top, over the smallest shape with
    /// a point of straight edge. Stretching `stretch` fits any width.
    func feather(scale: CGFloat) -> (width: Int, height: Int, alpha: [UInt8]) {
        let size = featherSize
        let width = Int((size.width * scale).rounded())
        let rows = Int((size.height * scale).rounded())
        var alpha = [UInt8](repeating: 0, count: width * rows)
        for y in 0..<rows {
            for x in 0..<width {
                let point = CGPoint(x: (CGFloat(x) + 0.5) / scale, y: (CGFloat(y) + 0.5) / scale)
                let depth = depth(of: point, in: size).depth
                let k = min(max((depth - featherFrom) / (featherTo - featherFrom), 0), 1)
                alpha[y * width + x] = UInt8(255 * k * k * (3 - 2 * k))
            }
        }
        return (width, rows, alpha)
    }

    func featherImage(scale: CGFloat) -> CGImage? {
        let feather = feather(scale: scale)
        let pixels = feather.alpha.flatMap { [$0, $0, $0, $0] }
        guard let provider = CGDataProvider(data: Data(pixels) as CFData) else { return nil }
        return CGImage(
            width: feather.width, height: feather.height, bitsPerComponent: 8, bitsPerPixel: 32,
            bytesPerRow: feather.width * 4,
            space: CGColorSpace(name: CGColorSpace.sRGB) ?? CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGBitmapInfo(rawValue: CGImageAlphaInfo.premultipliedLast.rawValue), provider: provider,
            decode: nil, shouldInterpolate: true, intent: .defaultIntent)
    }

    /// The part of `feather` that stretches, as fractions of its size. A
    /// capsule has no straight edge down its ends, so it only stretches wider.
    var stretch: CGRect {
        let size = featherSize
        let x = radius / size.width
        guard hasStraightSides else { return CGRect(x: x, y: 0, width: 1 / size.width, height: 1) }
        return CGRect(x: x, y: radius / size.height, width: 1 / size.width, height: 1 / size.height)
    }

    private var featherSize: CGSize {
        CGSize(width: radius * 2 + 1, height: hasStraightSides ? radius * 2 + 1 : height)
    }

    private var hasStraightSides: Bool { height > radius * 2 }
}

extension GlassLens {
    /// The status pill's capsule, whose bend grows with its height.
    static func capsule(height: CGFloat) -> GlassLens {
        GlassLens(
            height: height, radius: height / 2, bezel: height * 0.28, bend: height * 0.17,
            featherFrom: height * 0.06, featherTo: height * 0.28, cells: .everywhere)
    }

    /// A thin rim, since small text runs close to a pane's edge.
    static func pane(height: CGFloat, radius: CGFloat) -> GlassLens {
        GlassLens(
            height: height, radius: radius, bezel: 10, bend: 9, featherFrom: 1, featherTo: 8, cells: .rim)
    }
}

extension CGPath {
    static func capsule(in rect: CGRect) -> CGPath {
        rounded(rect, radius: rect.height / 2)
    }

    static func rounded(_ rect: CGRect, radius: CGFloat) -> CGPath {
        CGPath(roundedRect: rect, cornerWidth: radius, cornerHeight: radius, transform: nil)
    }
}
