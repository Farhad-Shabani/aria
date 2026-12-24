import SwiftUI

struct InstallingPage: View {
    @ObservedObject var state: SetupState

    var body: some View {
        ForEach(state.installRows, id: \.step) { row in
            CardRow(isDivided: row.step != state.installRows.last?.step) {
                VStack(alignment: .leading, spacing: 8) {
                    LabeledContent {
                        mark(row.progress)
                    } label: {
                        Text(row.title).foregroundStyle(
                            row.progress == .pending ? AnyShapeStyle(PaneInk.dim) : AnyShapeStyle(.primary))
                    }
                    .accessibilityValue(spoken(row.progress))
                    if row.step == .models, let transfer = state.runningDownload {
                        total(transfer)
                        if state.downloadProgress.count > 1 {
                            DisclosureGroup("Details") {
                                ForEach(state.downloadProgress.keys.sorted(), id: \.self) { model in
                                    if let progress = state.downloadProgress[model] { bar(model, progress) }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    @ViewBuilder private func mark(_ progress: SetupState.InstallRow.Progress) -> some View {
        switch progress {
        case .pending:
            StatusMark(isDone: false)
        case .running:
            ProgressView().controlSize(.small)
        case .done:
            StatusMark(isDone: true)
        }
    }

    /// The mark is hidden from VoiceOver, so the row says its progress.
    private func spoken(_ progress: SetupState.InstallRow.Progress) -> String {
        switch progress {
        case .pending: "Not started"
        case .running: "In progress"
        case .done: "Done"
        }
    }

    /// The one wait people ask about, in Software Update's form.
    private func total(_ transfer: ModelTransfer) -> some View {
        ProgressView(value: transfer.fraction) {
            Text("\(transfer.progress)")
                .monospacedDigit()
        } currentValueLabel: {
            if transfer.fraction < 1 {
                Text(state.downloadTimeLeft ?? "Estimating time remaining…")
            }
        }
    }

    private func bar(_ model: String, _ progress: Aria_Setup_V1_DownloadProgress) -> some View {
        let transfer = ModelTransfer(
            received: min(progress.receivedBytes, progress.totalBytes), total: progress.totalBytes)
        return ProgressView(value: transfer.fraction) {
            Text("\(state.title(ofModel: model)) · \(transfer.progress)")
                .setupNote()
        }
    }
}

/// An install row's mark: an empty circle, then a check once it's done.
private struct StatusMark: View {
    let isDone: Bool

    var body: some View {
        Image(systemName: isDone ? "checkmark.circle.fill" : "circle")
            .foregroundStyle(isDone ? AnyShapeStyle(.tint) : AnyShapeStyle(PaneInk.dim))
            .accessibilityHidden(true)
    }
}
