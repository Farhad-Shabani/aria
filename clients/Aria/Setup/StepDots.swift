import SwiftUI

/// Where setup stands, one dot per stage. A dot for a step walked since the
/// install goes back to it.
struct StepDots: View {
    @ObservedObject var state: SetupState
    @ScaledMetric(relativeTo: .body) private var side: CGFloat = 7

    var body: some View {
        HStack(spacing: side * 1.6) {
            ForEach(SetupProgress.Stage.allCases, id: \.self) { stage in
                dot(stage)
            }
        }
    }

    @ViewBuilder private func dot(_ stage: SetupProgress.Stage) -> some View {
        let status = state.progress.status(of: stage)
        let label = Text("\(stage.title), \(Self.spoken(status))")
        if state.canRevisit(stage) {
            Button {
                state.revisit(stage)
            } label: {
                mark(status).padding(4).contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(label)
            .accessibilityHint("Goes back to this step.")
        } else {
            mark(status).padding(4).accessibilityElement().accessibilityLabel(label)
        }
    }

    private func mark(_ status: SetupProgress.Status) -> some View {
        Group {
            switch status {
            case .current:
                Circle().fill(BrandColor.glow).shadow(color: BrandColor.glow.color.opacity(0.6), radius: 4)
            case .done:
                Circle().fill(BrandColor.ink.color.opacity(0.6))
            case .upcoming:
                Circle().fill(BrandColor.ink.color.opacity(0.16))
            case .skipped:
                Circle().strokeBorder(BrandColor.ink.color.opacity(0.35))
            case .failed:
                Circle().strokeBorder(Color.failure, lineWidth: 1.5)
            }
        }
        .frame(width: side, height: side)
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
