import SwiftUI

/// Settings notices that aren't setup items, at the top of Settings.
struct SettingsAttentionView: View {
    @ObservedObject var poller: StatusPoller
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        ForEach(store.notices, id: \.self) { item in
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
        if let openFailure = store.health.openFailure {
            NoticeText(notice: openFailure).font(.caption)
        }
    }
}
