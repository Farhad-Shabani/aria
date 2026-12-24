import SwiftUI

/// Where setup stands, one dash per stage. The current one opens into two hairline waves, after the
/// logo's. A dash for a step walked since the install goes back to it.
struct StepDashes: View {
    private static let dash: CGFloat = 8
    private static let openDash: CGFloat = 32
    private static let gap: CGFloat = 8
    private static let height: CGFloat = 20
    private static let lineWidth: CGFloat = 1.2

    @ObservedObject var state: SetupState
    @ScaledMetric(relativeTo: .body) private var scale: CGFloat = 1
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        HStack(spacing: 0) {
            ForEach(SetupProgress.Stage.allCases, id: \.self) { stage in
                let status = state.progress.status(of: stage)
                mark(status)
                    .frame(
                        width: (status == .current ? Self.openDash : Self.dash) * scale, height: Self.height * scale
                    )
                    .padding(.horizontal, Self.gap / 2 * scale)
                    // Over the mark, so becoming a button doesn't replace it halfway through opening.
                    .overlay { target(stage, status) }
            }
        }
        .animation(reduceMotion ? nil : .smooth(duration: 0.5), value: state.step)
    }

    private func mark(_ status: SetupProgress.Status) -> some View {
        let isOpen = status == .current
        let style = StrokeStyle(lineWidth: Self.lineWidth * scale, lineCap: .round, lineJoin: .round)
        return ZStack {
            // Hidden while closed, where both lie on one line and see-through ink would double.
            Strand(index: 1, opening: isOpen ? 1 : 0)
                .stroke(Self.color(of: status), style: style)
                .opacity(isOpen ? 0.6 : 0)
            Strand(index: 0, opening: isOpen ? 1 : 0)
                .stroke(Self.color(of: status), style: style)
        }
    }

    @ViewBuilder private func target(_ stage: SetupProgress.Stage, _ status: SetupProgress.Status) -> some View {
        let label = Text("\(stage.title), \(Self.spoken(status))")
        if state.canRevisit(stage) {
            Button {
                state.revisit(stage)
            } label: {
                Color.clear.contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(label)
            .accessibilityHint("Goes back to this step.")
        } else {
            Color.clear.accessibilityElement().accessibilityLabel(label)
        }
    }

    private static func color(of status: SetupProgress.Status) -> Color {
        switch status {
        case .current: BrandColor.glow.color
        // Bright means behind, so the dim ones count what's left.
        case .done, .skipped: BrandColor.ink.color.opacity(0.75)
        case .upcoming: BrandColor.ink.color.opacity(0.4)
        case .failed: .failure
        }
    }

    private static func spoken(_ status: SetupProgress.Status) -> String {
        switch status {
        case .done: "done"
        case .current: "current"
        case .upcoming: "not started"
        case .skipped: "skipped"
        case .failed: "didn’t finish"
        }
    }
}

/// One of the mark's two hairlines: a flat dash at `opening` 0, a full wave at 1. Both meet at the ends.
private struct Strand: Shape {
    /// 0 for the upper, 1 for the lower.
    let index: Int
    var opening: Double

    /// Shares of the height.
    private static let waveHeight = 0.27
    private static let spread = 0.2
    /// How far the lower one runs ahead, in radians, so the gap holds where the wave is steep.
    private static let lead = 0.45
    private static let segmentCount = 40

    var animatableData: Double {
        get { opening }
        set { opening = newValue }
    }

    func path(in rect: CGRect) -> Path {
        Path { path in
            path.addLines(
                (0...Self.segmentCount).map { segment in
                    let along = Double(segment) / Double(Self.segmentCount)
                    let bell = opening * sin(.pi * along)
                    let wave = Self.waveHeight * sin(2 * .pi * along + Double(index) * Self.lead)
                    let offset = Self.spread * (Double(index) - 0.5)
                    return CGPoint(
                        x: rect.minX + rect.width * along, y: rect.midY + rect.height * bell * (offset - wave))
                })
        }
    }
}
