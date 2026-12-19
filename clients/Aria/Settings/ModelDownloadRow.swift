import SwiftUI

struct ModelDownloadRow: View {
    let id: String
    let title: String
    /// Markdown, shown while the row is idle.
    let detail: String
    @ObservedObject var download: ModelDownload
    @EnvironmentObject private var runner: SetupRunner
    var isUpgrade = false
    let downloaded: @MainActor () async -> Void

    private var state: ModelDownload.State { download.state(of: id) }

    var body: some View {
        LabeledContent {
            button
        } label: {
            if isUpgrade {
                Label {
                    Text(title)
                    status
                } icon: {
                    Image(systemName: "arrow.down.to.line").foregroundStyle(.tint)
                        .accessibilityHidden(true)
                }
            } else {
                Text(title)
                status
            }
        }
        .onChange(of: state) { _, state in
            guard case .failed(let message) = state else { return }
            NSAccessibility.announce(message)
        }
    }

    @ViewBuilder
    private var status: some View {
        switch state {
        case .idle: Text(markdown: detail)
        case .downloading(let transfer):
            ProgressView(value: transfer?.fraction)
                .accessibilityLabel("Downloading \(title)")
            if let transfer {
                Text("Downloading… \(transfer.progress)")
                    .monospacedDigit()
            } else {
                Text("Downloading…")
            }
        case .finishing:
            ProgressView()
                .accessibilityLabel("Finishing setup")
            Text("Finishing…")
        case .failed(let message): Text(message)
        }
    }

    @ViewBuilder
    private var button: some View {
        switch state {
        case .downloading, .finishing:
            Button("Cancel") { download.cancel() }
                .disabled(state == .finishing)
        case .idle, .failed:
            Button(isUpgrade ? "Upgrade" : "Download") { download.start(id, then: downloaded) }
                .disabled(runner.isRunning)
        }
    }
}
