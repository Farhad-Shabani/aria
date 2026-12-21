import CoreGraphics

struct GlassLens {
    let height: CGFloat

    var radius: CGFloat { height / 2 }
    /// How far in from the rim the bend reaches.
    var bezel: CGFloat { height * 0.28 }
    /// How far in the rim itself reads from.
    var bend: CGFloat { height * 0.17 }
    static let edgeBlur: CGFloat = 0.8
    var coreBlur: CGFloat { height * 0.2 }
    /// The blurred core fades in between these depths, so the rim stays clear.
    var featherFrom: CGFloat { height * 0.06 }
    var featherTo: CGFloat { height * 0.28 }

    /// Where a layer reads a point from and where it draws it, as fractions
    /// of the layer's size.
    struct Vertex {
        var from: CGPoint
        var to: CGPoint
    }

    struct Mesh {
        let columns: Int
        let rows: Int
        /// Row by row from the top, `columns` to a row.
        let vertices: [Vertex]
    }

    /// How far inside a capsule's edge a point lies, negative outside, and
    /// the unit direction from the capsule's spine out through the point.
    static func depth(of point: CGPoint, in size: CGSize) -> (depth: CGFloat, out: CGVector) {
        let radius = size.height / 2
        let x = point.x - min(max(point.x, radius), size.width - radius)
        let y = point.y - radius
        let length = hypot(x, y)
        return (radius - length, length > 0 ? CGVector(dx: x / length, dy: y / length) : .zero)
    }

    /// Vertices sit densely across the round ends, where the bend changes
    /// fastest. The straight middle bends only up and down, so one cell spans
    /// it at any width.
    func mesh(width: CGFloat) -> Mesh {
        let size = CGSize(width: max(width, height), height: height)
        let steps = Int(radius.rounded(.up))
        let cap = (0...steps).map { radius * CGFloat($0) / CGFloat(steps) }
        let xs = cap + cap.map { size.width - radius + $0 }
        let rows = Int((height * 2).rounded(.up)) + 1
        var vertices: [Vertex] = []
        vertices.reserveCapacity(xs.count * rows)
        for row in 0..<rows {
            for x in xs {
                let point = CGPoint(x: x, y: height * CGFloat(row) / CGFloat(rows - 1))
                let (depth, out) = Self.depth(of: point, in: size)
                var from = point
                if depth < bezel {
                    // Left to grow past 1 outside the capsule, so a cell
                    // that straddles the edge keeps the bend's slope up to it.
                    let k = 1 - depth / bezel
                    from.x -= out.dx * k * k * bend
                    from.y -= out.dy * k * k * bend
                }
                vertices.append(
                    Vertex(
                        from: CGPoint(x: from.x / size.width, y: from.y / height),
                        to: CGPoint(x: point.x / size.width, y: point.y / height)))
            }
        }
        return Mesh(columns: xs.count, rows: rows, vertices: vertices)
    }

    /// The core's alpha, row by row from the top, over a capsule one point
    /// longer than a circle. Stretching its middle column fits any width.
    func feather(scale: CGFloat) -> (width: Int, height: Int, alpha: [UInt8]) {
        let size = CGSize(width: height + 1, height: height)
        let width = Int((size.width * scale).rounded())
        let rows = Int((size.height * scale).rounded())
        var alpha = [UInt8](repeating: 0, count: width * rows)
        for y in 0..<rows {
            for x in 0..<width {
                let point = CGPoint(x: (CGFloat(x) + 0.5) / scale, y: (CGFloat(y) + 0.5) / scale)
                let depth = Self.depth(of: point, in: size).depth
                let k = min(max((depth - featherFrom) / (featherTo - featherFrom), 0), 1)
                alpha[y * width + x] = UInt8(255 * k * k * (3 - 2 * k))
            }
        }
        return (width, rows, alpha)
    }
}

extension CGPath {
    static func capsule(in rect: CGRect) -> CGPath {
        CGPath(roundedRect: rect, cornerWidth: rect.height / 2, cornerHeight: rect.height / 2, transform: nil)
    }
}
