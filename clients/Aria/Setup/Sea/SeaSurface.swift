import CoreGraphics
import Foundation

/// The website's sea: perspective lines riding layered swells, seen at a slant.
enum SeaSurface {
    struct Sample {
        let point: CGPoint
        /// How lit the water is here, 0 to 1.
        let brightness: Double
    }

    struct Line {
        /// 0 at the horizon, 1 at the nearest line, just below the window.
        let depth: Double
        let width: Double
        let samples: [Sample]
    }

    private struct Swell {
        let length: Double
        let height: Double
        let slope: Double
        let phase: Double
        let period: Double
        let cosine: Double
        let sine: Double

        init(length: Double, height: Double, angle: Double, slope: Double, phase: Double) {
            self.length = length
            self.height = height
            self.slope = slope
            self.phase = phase
            period = length.squareRoot() / 3.9
            cosine = cos(angle)
            sine = sin(angle)
        }
    }

    static let lineCount = 20
    static let segmentCount = 120

    private static let swells = [
        Swell(length: 760, height: 17, angle: 0.22, slope: 0.5, phase: 0),
        Swell(length: 360, height: 7, angle: -0.45, slope: 0.35, phase: 1.3),
        Swell(length: 170, height: 2.6, angle: 0.8, slope: 0, phase: 2.4),
    ]
    private static let peak = 26.6

    /// The water's lines, farthest first. `horizon` is a share of the height;
    /// `amplitude` scales the swells, and at 0 the water lies flat and still.
    static func lines(in size: CGSize, at time: Double, amplitude: Double, horizon: Double) -> [Line] {
        let top = size.height * horizon
        return (0..<lineCount).map { index in
            let depth = Double(index) / Double(lineCount - 1)
            let scale = 0.12 + 0.88 * depth
            let base = top + (size.height * 1.04 - top) * pow(depth, 1.8)
            let fog = min(1, depth * 5)
            let samples = (0...segmentCount).map { segment in
                let along = Double(segment) / Double(segmentCount)
                let across = -24 + (size.width + 48) * along
                let (height, drift) = wave(
                    x: (across - size.width / 2) / scale, z: 900 * (1 - depth), time: time)
                let crest = min(1, max(0, (height / peak + 1) / 2))
                let brightness = (0.16 + 0.5 * depth) * (0.55 + 0.45 * crest) * (0.3 + 0.7 * fog)
                return Sample(
                    point: CGPoint(
                        x: across + drift * scale * amplitude,
                        y: base - height * (size.height / 380) * scale * amplitude),
                    brightness: min(1, brightness))
            }
            return Line(depth: depth, width: 0.6 + 1.4 * depth * depth, samples: samples)
        }
    }

    private static func wave(x: Double, z: Double, time: Double) -> (height: Double, drift: Double) {
        var height = 0.0
        var drift = 0.0
        for swell in swells {
            let theta =
                (2 * .pi / swell.length) * (swell.cosine * x + swell.sine * z)
                - (2 * .pi / swell.period) * time + swell.phase
            height += swell.height * cos(theta)
            drift -= swell.slope * swell.height * sin(theta) * swell.cosine
        }
        return (height, drift)
    }
}
