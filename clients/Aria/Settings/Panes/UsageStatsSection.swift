import SwiftUI

struct UsageStatsSection: View {
    @ObservedObject var stats: StatsState
    @State private var isConfirmingReset = false

    var body: some View {
        Section {
            SettingControlRow(.keepUsageStats)
            if stats.phase.hasTotals || stats.resetFailure != nil { resetRow }
        } header: {
            Text(SettingsPane.stats.title)
        } footer: {
            Text("Stats are only numbers, never what you say. They stay on your Mac.")
        }
    }

    private var resetRow: some View {
        LabeledContent {
            Button("Reset…", role: .destructive) { isConfirmingReset = true }
                .disabled(stats.isResetting)
                .confirmationDialog("Reset Your Stats?", isPresented: $isConfirmingReset) {
                    Button("Reset", role: .destructive) { Task { await stats.reset() } }
                } message: {
                    Text("This permanently deletes your stats. Your history stays.")
                }
        } label: {
            Text("Your stats")
            NoticeText(notice: stats.resetFailure?.message)
        }
    }
}
