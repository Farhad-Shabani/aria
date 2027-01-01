import SwiftUI

struct DictationSettings: View {
    let settings: DaemonSettings
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        SettingsForm(settings: settings) { _ in
            Section("Text") {
                SettingControlRow(.deliver)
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
