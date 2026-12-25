import SwiftUI

struct PrivacySettings: View {
    let settings: DaemonSettings
    @EnvironmentObject private var store: SettingsStore

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section("History") {
                SettingRow(.saveHistory)
                SettingRow(.keepAudio)
                if store.control(.transcriptsFolder) != nil {
                    TranscriptsFolderRow(folder: settings.transcriptsDir)
                }
            }
            Section {
                SettingRow(.memory)
            } footer: {
                Text("Aria sends the requests you speak to Claude to remember facts.")
            }
        }
    }
}
