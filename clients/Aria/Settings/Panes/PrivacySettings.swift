import SwiftUI

struct PrivacySettings: View {
    let settings: DaemonSettings

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section("History") {
                SettingRow(.saveHistory)
                SettingRow(.keepAudio)
                // A daemon from before this row sends none.
                if !settings.transcriptsDir.isEmpty {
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
