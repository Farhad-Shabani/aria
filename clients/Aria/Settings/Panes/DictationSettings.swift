import SwiftUI

struct DictationSettings: View {
    let settings: DaemonSettings
    @ObservedObject var setup: SetupStatus
    let engineChange: SttEngineChange
    let download: ModelDownload
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section {
                SpeechModelPicker(setup: setup, engineChange: engineChange, download: download)
                SettingControlRow(.deliver)
            }
            Section("Text") {
                SettingControlRow(.output)
                SettingControlRow(.cleanUpText)
            }
            Section("Recording") {
                SettingControlRow(.microphone)
                    .task { await store.microphones.run() }
                SettingControlRow(.muteWhileRecording)
                SettingControlRow(.keepMicrophoneOpen)
                SettingControlRow(.returnSends)
                SettingControlRow(.autoStop)
            }
        }
    }
}
