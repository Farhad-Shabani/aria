import SwiftUI

struct GeneralSettings: View {
    @Environment(\.openWindow) private var openWindow
    @ObservedObject var settings: DaemonSettings
    let openAssistant: () -> Void
    let openStorage: () -> Void
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        Form {
            Section("Startup") {
                SettingControlRow(.openAtLogin)
            }
            Section {
                ItemLink(open: openAssistant) {
                    Text(SettingsRow.assistant.title)
                    Spacer()
                    Text(store.control(.assistant)?.value ?? "").foregroundStyle(.secondary)
                }
                .settingsRow(.assistant)
            }
            Section("On Screen") {
                SettingControlRow(.showStatusPill)
                SettingControlRow(.glass)
                SettingControlRow(.showInlinePreview)
                SettingControlRow(.showCaptions)
            }
            if let snapshot = settings.snapshot {
                Section {
                    SpeakingRateRow(stored: snapshot.ttsRate)
                        .settingsRow(.speakingRate)
                } header: {
                    Text("Spoken Content")
                } footer: {
                    Text("Sets how fast Aria reads text aloud, as in Aria Setup and with `aria say`.")
                }
            }
            Section {
                ItemLink(open: openStorage) {
                    Text(SettingsRow.storage.title)
                    Spacer()
                    Text(store.control(.storage)?.value ?? "").foregroundStyle(.secondary)
                }
                .settingsRow(.storage)
            }
            Section {
                LabeledContent(SettingsRow.ariaSetup.title) {
                    Button("Open…") { openWindow(id: WindowID.setup) }
                }
                .settingsRow(.ariaSetup)
            }
        }
        .onAppear { store.refreshLocal() }
    }
}

private struct SpeakingRateRow: View {
    let stored: Double
    @EnvironmentObject private var store: AllSettings
    /// Held locally while the thumb moves, then pushed once when it lands.
    @State private var rate = 1.0

    var body: some View {
        LabeledContent {
            HStack {
                // A step would make macOS draw tick marks, so the value is rounded when the thumb lands instead.
                Slider(value: $rate, in: DictationEdits.speakingRateRange) { editing in
                    guard !editing else { return }
                    rate = DictationEdits.roundedSpeakingRate(rate)
                    _ = store.apply(.speakingRate(rate))
                }
                .frame(maxWidth: 160)
                Text(DictationEdits.speakingRateTitle(rate))
                    .monospacedDigit()
            }
        } label: {
            Text(SettingsRow.speakingRate.title)
        }
        .onChange(of: stored, initial: true) { _, stored in
            rate = stored
        }
    }
}
