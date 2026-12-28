import SwiftUI

/// One week’s line of water.
struct Swell {
    private struct Ripple {
        let height: Double
        let frequency: Double
        let drift: Double
    }

    private static let ripples = [
        Ripple(height: 1.6, frequency: 0.012, drift: 5), Ripple(height: 0.9, frequency: 0.027, drift: -9),
    ]
    private static let shore = 0.96
    private static let waterShare = 0.84
    /// Limit the water's height in tall windows so the waves don't stretch.
    private static let waterPerWidth = 0.5
    /// One day's maximum lift on the nearest line, as a fraction of the water's height.
    private static let reach = 0.5
    private static let farWidth = 0.74
    private static let farLift = 0.1
    /// Exponents above 1 crowd the lines and shrink the crests near the horizon.
    private static let crowding = 1.65
    private static let shrinking = 1.7
    /// A crest’s reach to each side, as a share of the width.
    private static let farSpread = 0.04
    private static let nearSpread = 0.034
    private static let step: CGFloat = 2
    static let margin: CGFloat = 12

    /// 0 at the horizon, 1 for the last seven days.
    let depth: Double
    let spread: CGFloat
    private let days: [Double]
    private let scale: Double
    private let level: CGFloat
    private let lift: CGFloat
    private let span: CGFloat
    private let center: CGFloat

    /// `days` are heights from 0 to 1.
    init(days: [Double], row: Int, in size: CGSize) {
        self.days = days
        depth = Double(row) / Double(WordSea.weekCount - 1)
        scale = Self.farWidth + (1 - Self.farWidth) * depth
        span = size.width - Self.margin * 2
        center = size.width / 2
        let water = min(size.height * Self.waterShare, size.width * Self.waterPerWidth)
        level = size.height * Self.shore - water * (1 - pow(depth, Self.crowding))
        lift = water * Self.reach * (Self.farLift + (1 - Self.farLift) * pow(depth, Self.shrinking))
        spread = size.width * (Self.farSpread + (Self.nearSpread - Self.farSpread) * depth) * scale
    }

    func x(ofDay day: Int) -> CGFloat {
        center + ((Double(day) + 0.5) / Double(CalendarDay.daysPerWeek) - 0.5) * span * scale
    }

    func y(at x: CGFloat) -> CGFloat {
        let water = Self.ripples.reduce(0.0) { height, ripple in
            height + ripple.height * sin(x * ripple.frequency / scale + depth * ripple.drift)
        }
        let crests = days.indices.reduce(0.0) { height, day in
            guard days[day] > 0 else { return height }
            let distance = (x - self.x(ofDay: day)) / spread
            return height + days[day] * exp(-distance * distance / 2)
        }
        return level - water * scale - lift * crests
    }

    func paths(in size: CGSize) -> (line: Path, water: Path) {
        let edge = size.width + Self.step
        var line = Path()
        line.addLines(stride(from: 0, through: edge, by: Self.step).map { CGPoint(x: $0, y: y(at: $0)) })
        var water = line
        water.addLine(to: CGPoint(x: edge, y: size.height))
        water.addLine(to: CGPoint(x: 0, y: size.height))
        water.closeSubpath()
        return (line, water)
    }
}
