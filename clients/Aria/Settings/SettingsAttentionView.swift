import SwiftUI
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SettingsAttention")

/// Settings notices that aren't setup items, at the top of Settings.
struct SettingsAttentionView: View {
    @ObservedObject var health: SettingsHealth
    @ObservedObject var poller: StatusPoller
    @ObservedObject var settings: DaemonSettings

    private var items: [SettingsAttention] {
        SettingsAttention.all(
            status: health.status,
            isReadOnly: settings.isReadOnlyFailure,
            hasUnsavedChange: settings.hasUnsavedChange && !settings.isReadOnlyFailure
        )
    }

    var body: some View {
        ForEach(items, id: \.self) { item in
            VStack(alignment: .leading, spacing: 4) {
                Text(item.message)
                    .font(.caption)
                    .foregroundStyle(item.isProblem ? AnyShapeStyle(.failure) : AnyShapeStyle(.secondary))
                    .frame(maxWidth: .infinity, alignment: .leading)
                if item == .restartNeeded {
                    HStack {
                        Button(SettingsAttention.restartTitle) {
                            Task { await poller.restartToApply() }
                        }
                        .disabled(poller.state == .working)
                        if poller.state == .working {
                            ProgressView().controlSize(.small)
                        }
                    }
                }
            }
        }
        if let openFailure = health.openFailure {
            NoticeText(notice: openFailure).font(.caption)
        }
    }
}

extension StatusPoller {
    /// Restarts Aria so the settings it reads only at the start take effect. The poller shows a failure.
    func restartToApply() async {
        do {
            try await restart()
        } catch {
            log.error("Restart to apply failed: \(String(describing: error), privacy: .private)")
        }
    }
}
