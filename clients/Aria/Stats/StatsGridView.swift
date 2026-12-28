import SwiftUI

struct StatsGridView: View {
    private static let width: CGFloat = 432
    private static let gapShare: CGFloat = 0.2
    private static let pitch = width / (CGFloat(StatsGrid.weekCount) - gapShare)

    private static let gap = pitch * gapShare
    private static let side = pitch - gap

    let grid: StatsGrid

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            months
            HStack(spacing: Self.gap) {
                ForEach(grid.weeks.indices, id: \.self) { column(grid.weeks[$0]) }
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(grid.grouping == .daily ? "Words each day" : "Words each week")
    }

    private var months: some View {
        ZStack(alignment: .leading) {
            ForEach(grid.months, id: \.week) { month in
                Text(month.name).offset(x: CGFloat(month.week) * Self.pitch)
            }
        }
        .font(.caption)
        .foregroundStyle(.secondary)
        .accessibilityHidden(true)
    }

    @ViewBuilder
    private func column(_ week: StatsGrid.Week) -> some View {
        switch week.labels {
        case .days(let labels):
            VStack(spacing: Self.gap) {
                ForEach(week.shades.indices, id: \.self) { day in
                    if labels.indices.contains(day) {
                        square(week.shades[day])
                            .help(labels[day])
                            .accessibilityElement()
                            .accessibilityLabel(labels[day])
                    } else {
                        square(week.shades[day]).accessibilityHidden(true)
                    }
                }
            }
        case .week(let label):
            VStack(spacing: Self.gap) {
                ForEach(week.shades.indices, id: \.self) { square(week.shades[$0]) }
            }
            .contentShape(Rectangle())
            .help(label)
            .accessibilityElement()
            .accessibilityLabel(label)
        }
    }

    private func square(_ shade: StatsGrid.Shade) -> some View {
        RoundedRectangle(cornerRadius: Self.side / 4)
            .fill(style(of: shade))
            .frame(width: Self.side, height: Self.side)
    }

    private func style(of shade: StatsGrid.Shade) -> AnyShapeStyle {
        switch shade {
        case .future: AnyShapeStyle(.clear)
        case .empty: AnyShapeStyle(.primary.opacity(0.06))
        case .first: AnyShapeStyle(.tint.opacity(0.34))
        case .second: AnyShapeStyle(.tint.opacity(0.56))
        case .third: AnyShapeStyle(.tint.opacity(0.78))
        case .fourth: AnyShapeStyle(.tint)
        }
    }
}
