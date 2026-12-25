import SwiftUI

struct DictationSettings: View {
    let settings: DaemonSettings
    @ObservedObject var setup: SetupStatus
    let engineChange: SttEngineChange
    let download: ModelDownload

    var body: some View {
        SettingsForm(settings: settings) { editor in
            let unavailable = DictationEdits.streamingUnavailable(
                for: editor.snapshot.outputMode, in: settings.streamingUnavailable)
            let delivery = DictationEdits.shownDelivery(editor.snapshot.deliveryMode, canStream: unavailable == nil)
            Section {
                SpeechModelPicker(setup: setup, engineChange: engineChange, download: download)
                deliveryPicker(editor, shown: delivery, unavailable: unavailable)
                    .settingsRow(.deliver)
            }
            Section {
                output(editor)
                    .settingsRow(.output)
                Toggle(isOn: editor.binding(\.cleanupEnabled, \.cleanupEnabled)) {
                    Text(SettingsRow.cleanUpText.title)
                    Text(
                        "When Language is set to English, Aria removes fillers like “um” and words repeated by accident."
                    )
                }
                .settingsRow(.cleanUpText)
            } header: {
                Text("Text")
            }
            Section("Recording") {
                MicrophonePicker(editor: editor)
                    .settingsRow(.microphone)
                Toggle(isOn: editor.binding(\.muteSound, \.muteSound)) {
                    Text(SettingsRow.muteWhileRecording.title)
                    Text(
                        "Mutes other apps until recording stops. Apps already using the microphone, such as a call, keep playing."
                    )
                }
                .settingsRow(.muteWhileRecording)
                Toggle(isOn: editor.binding(\.holdMicrophone, \.holdMicrophone)) {
                    Text(SettingsRow.keepMicrophoneOpen.title)
                    Text(
                        "Keeps words you say as you tap the Aria key. With Bluetooth headphones, recording starts right away."
                    )
                }
                .settingsRow(.keepMicrophoneOpen)
                Toggle(isOn: editor.binding(\.returnSends, \.returnSends)) {
                    Text(SettingsRow.returnSends.title)
                    Text("Pressing Return stops recording, then sends what you said.")
                }
                .settingsRow(.returnSends)
                autoStop(editor)
                    .settingsRow(.autoStop)
            }
        }
    }

    private func output(_ editor: SettingsEditor) -> some View {
        Picker(SettingsRow.output.title, selection: editor.binding(\.outputMode, \.outputMode)) {
            ForEach(DictationEdits.outputModes, id: \.self) { mode in
                Text(mode.title).tag(mode)
            }
        }
    }

    private func deliveryPicker(
        _ editor: SettingsEditor, shown: Aria_Daemon_V1_DeliveryMode,
        unavailable: Aria_Daemon_V1_StreamingUnavailable?
    ) -> some View {
        Picker(
            selection: editor.binding(shown) { mode, edit in
                edit.deliveryMode = mode
            }
        ) {
            ForEach(DictationEdits.deliveryModes, id: \.self) { mode in
                Text(mode.title).tag(mode)
            }
        } label: {
            Text(SettingsRow.deliver.title)
            if let unavailable {
                let models = setup.speechModels
                Text(unavailable.explanation(model: models.current.flatMap(models.model)?.label))
            }
        }
        .disabled(unavailable != nil)
    }

    private func autoStop(_ editor: SettingsEditor) -> some View {
        Picker(selection: editor.binding(\.autoStopMs, \.autoStopMs)) {
            ForEach(DictationEdits.autoStopChoices(including: editor.snapshot.autoStopMs), id: \.self) {
                Text(DictationEdits.autoStopTitle($0)).tag($0)
            }
        } label: {
            Text(SettingsRow.autoStop.title)
            Text("Stops a tapped recording after this much silence.")
        }
    }
}
