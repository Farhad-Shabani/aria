// The Aria logo. Not licensed under GPL-3.0; see assets/brand/LICENSE.

import SwiftUI

/// Aria's name in the logo's strokes.
struct Wordmark: Shape {
    static let bounds = CGRect(x: 0, y: -35.38, width: 332.2, height: 136.58)
    static let lineWidth = 11.6

    private static let strokes: [Path] = [
        Path(ellipseIn: CGRect(x: 5.8, y: 4.6, width: 90.8, height: 90.8)),
        line(from: CGPoint(x: 96.6, y: 50), to: CGPoint(x: 96.6, y: 100)),
        Path { path in
            path.move(to: CGPoint(x: 135.2, y: 100))
            path.addLine(to: CGPoint(x: 135.2, y: 42.6))
            path.addArc(
                center: CGPoint(x: 173.2, y: 42.6), radius: 38, startAngle: .degrees(180), endAngle: .degrees(270),
                clockwise: false)
            path.addLine(to: CGPoint(x: 180.2, y: 4.6))
        },
        line(from: CGPoint(x: 201, y: 0), to: CGPoint(x: 201, y: 100)),
        Path(ellipseIn: CGRect(x: 235.6, y: 4.6, width: 90.8, height: 90.8)),
        line(from: CGPoint(x: 326.4, y: 50), to: CGPoint(x: 326.4, y: 100)),
    ]
    private static let dot = (center: CGPoint(x: 201, y: -27.55), radius: 7.83)

    func path(in rect: CGRect) -> Path {
        let scale = rect.width / Self.bounds.width
        var path = Path()
        for stroke in Self.strokes { path.addPath(stroke) }
        // The dot is filled, so its ring sits half a stroke inside its edge.
        let radius = Self.dot.radius - Self.lineWidth / 2
        path.addEllipse(
            in: CGRect(
                x: Self.dot.center.x - radius, y: Self.dot.center.y - radius, width: radius * 2, height: radius * 2))
        return path.applying(
            CGAffineTransform(translationX: -Self.bounds.minX, y: -Self.bounds.minY).concatenating(
                CGAffineTransform(scaleX: scale, y: scale)))
    }

    private static func line(from start: CGPoint, to end: CGPoint) -> Path {
        Path { path in
            path.move(to: start)
            path.addLine(to: end)
        }
    }
}
