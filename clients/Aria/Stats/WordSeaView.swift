import SwiftUI

/// Draw from back to front so each wave masks the ones behind it.
struct WordSeaView: View {
    let sea: WordSea
    let todayColor: Color
    /// Index into `last7Days`.
    let marked: Int?
    @Environment(\.colorScheme) private var colorScheme

    nonisolated static func day(at x: CGFloat, width: CGFloat) -> Int {
        let day = (x - Swell.margin) / (width - Swell.margin * 2) * CGFloat(CalendarDay.daysPerWeek)
        return min(max(Int(day), 0), CalendarDay.daysPerWeek - 1)
    }

    var body: some View {
        Canvas { context, size in
            let ink = BrandColor.text(in: colorScheme).color
            for row in sea.weeks.indices {
                let swell = Swell(days: sea.weeks[row].map(sea.height(of:)), row: row, in: size)
                let (line, water) = swell.paths(in: size)
                context.blendMode = .destinationOut
                context.fill(water, with: .color(.black))
                context.blendMode = .normal
                if row < sea.weeks.count - 1 {
                    context.stroke(
                        line, with: .color(ink.opacity(0.07 + 0.45 * pow(swell.depth, 1.9))),
                        style: StrokeStyle(lineWidth: 0.6 + 0.6 * swell.depth, lineJoin: .round))
                } else {
                    context.stroke(
                        line, with: shading(of: swell, ink: ink, width: size.width),
                        style: StrokeStyle(lineWidth: 1.8, lineJoin: .round))
                    if let marked { mark(marked, on: swell, ink: ink, in: context) }
                }
            }
        }
        .accessibilityHidden(true)
    }

    private func shading(of swell: Swell, ink: Color, width: CGFloat) -> GraphicsContext.Shading {
        let water = ink.opacity(0.8)
        let last = CalendarDay.daysPerWeek - 1
        guard sea.last7Days[last].words > 0 else { return .color(water) }
        let center = swell.x(ofDay: last) / width
        let reach = swell.spread / width
        let stops = [(-2.6, water), (-0.9, todayColor), (0.9, todayColor), (2.6, water)].map { offset, color in
            Gradient.Stop(color: color, location: min(1, max(0, center + reach * offset)))
        }
        return .linearGradient(Gradient(stops: stops), startPoint: .zero, endPoint: CGPoint(x: width, y: 0))
    }

    private func mark(_ day: Int, on swell: Swell, ink: Color, in context: GraphicsContext) {
        let radius = 4.0
        let x = swell.x(ofDay: day)
        let dot = CGRect(x: x - radius, y: swell.y(at: x) - radius, width: radius * 2, height: radius * 2)
        context.fill(Path(ellipseIn: dot), with: .color(ink))
    }
}
