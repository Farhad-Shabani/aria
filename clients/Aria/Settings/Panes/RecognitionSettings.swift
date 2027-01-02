import SwiftUI

struct RecognitionSettings: View {
    @ObservedObject var settings: DaemonSettings
    @ObservedObject var voices: VoiceProfiles
    let serverStt: ServerStt
    @ObservedObject var setup: SetupStatus
    let engineChange: SttEngineChange
    let download: ModelDownload
    @Binding var requestedLanguage: String?
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        if settings.snapshot == nil, setup.items.contains(.server) {
            // The other settings load once Aria runs, which waits on this one.
            Form { ServerSttSection(server: serverStt, setup: setup) }
        } else {
            form
        }
    }

    private var form: some View {
        SettingsForm(settings: settings) { editor in
            SpeechSections(
                setup: setup, engineChange: engineChange, download: download, saved: editor.snapshot.sttLanguage,
                requestedLanguage: $requestedLanguage)
            VoiceSection(
                voices: voices, setup: setup, download: download, editor: editor)
            Section("Vocabulary") {
                SettingControlRow(.useProjectVocabulary)
                vocabularyFolder(editor)
                    .settingsRow(.vocabularyFolder)
            }
            ServerSttSection(server: serverStt, setup: setup)
        }
    }

    /// The daemon clears the folder when sent an empty path.
    private func vocabularyFolder(_ editor: SettingsEditor) -> some View {
        let control = store.control(.vocabularyFolder)
        return LabeledContent {
            HStack {
                Button("Choose…") {
                    if let path = Self.chooseFolder() { _ = store.apply(.daemon(\.vocabularyDir, path)) }
                }
                Button("Clear") { _ = store.apply(.daemon(\.vocabularyDir, "")) }
                    .disabled(!editor.snapshot.hasVocabularyDir)
            }
        } label: {
            Text(SettingsRow.vocabularyFolder.title)
            Text(control?.value ?? "")
                .lineLimit(1)
                .truncationMode(.middle)
        }
        .disabled(control?.isEnabled != true)
    }

    private static func chooseFolder() -> String? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = true
        panel.canChooseFiles = false
        panel.allowsMultipleSelection = false
        panel.prompt = "Use Folder"
        guard panel.runModal() == .OK, let url = panel.url else { return nil }
        return url.standardizedFileURL.path
    }
}
