import SwiftUI

struct PrivacySettings: View {
    let settings: DaemonSettings
    let stats: StatsState
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section("History") {
                SettingControlRow(.saveHistory)
                SettingControlRow(.keepAudio)
                if let name = store.control(.transcriptsFolder)?.value {
                    TranscriptsFolderRow(folder: settings.transcriptsDir, name: name)
                }
            }
            Section("Calls") {
                SettingControlRow(.callAlerts)
                SettingControlRow(.afterCall)
            }
            Section {
                SettingControlRow(.memory)
            } footer: {
                Text("Aria sends the requests you speak to Claude to remember facts.")
            }
            if store.offersStats { UsageStatsSection(stats: stats) }
        }
    }
}
