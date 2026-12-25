import SwiftUI

struct DictationSettings: View {
    let settings: DaemonSettings
    @ObservedObject var setup: SetupStatus
    let engineChange: SttEngineChange
    let download: ModelDownload
    @EnvironmentObject private var store: SettingsStore

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section {
                SpeechModelPicker(setup: setup, engineChange: engineChange, download: download)
                SettingRow(.deliver)
            }
            Section("Text") {
                SettingRow(.output)
                SettingRow(.cleanUpText)
            }
            Section("Recording") {
                SettingRow(.microphone)
                    .task { await store.microphones.run() }
                SettingRow(.muteWhileRecording)
                SettingRow(.keepMicrophoneOpen)
                SettingRow(.returnSends)
                SettingRow(.autoStop)
            }
        }
    }
}
