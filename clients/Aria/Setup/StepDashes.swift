import SwiftUI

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
                    // Wrapping the mark in a conditional button would restart its animation.
                    .overlay { target(stage, status) }
            }
        }
        .animation(reduceMotion ? nil : .smooth(duration: 0.5), value: state.step)
    }

    private func mark(_ status: SetupProgress.Status) -> some View {
        let isOpen = status == .current
        let style = StrokeStyle(lineWidth: Self.lineWidth * scale, lineCap: .round, lineJoin: .round)
        return ZStack {
            // The strands overlap when flat, so drawing both would change the dash's opacity.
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
        // Skipped steps look finished so only the remaining steps look dim.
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

private struct Strand: Shape {
    let index: Int
    var opening: Double

    private static let waveHeight = 0.27
    private static let spread = 0.2
    /// The lower wave leads by this angle in radians to keep the strands apart on steep slopes.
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
