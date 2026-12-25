import SwiftUI

struct ShortcutsSettings: View {
    let settings: DaemonSettings
    let askChord: ChordBinding
    let paletteChord: ChordBinding
    let openPrompt: (String) -> Void
    @EnvironmentObject private var store: AllSettings

    var body: some View {
        SettingsForm(settings: settings) { editor in
            Section {
                SettingControlRow(.ariaKey)
            } footer: {
                Text("Tap to dictate, or hold to talk. Requires permission in Privacy & Security.")
            }
            Section {
                HotkeyRecorder(
                    title: SettingsRow.openAria.title,
                    hotkey: editor.snapshot.promptListShortcut,
                    gesture: store.control(.openAria)?.value ?? "",
                    binding: paletteChord,
                    check: { chord in
                        try await editor.check { $0.promptListShortcut = Aria_Daemon_V1_Shortcut(.chord(chord)) }
                    }
                ) {
                    editor.set(\.promptListShortcut, to: Aria_Daemon_V1_Shortcut($0))
                }
                .disabled(!editor.snapshot.hasPromptListShortcut)
                .settingsRow(.openAria)
            } footer: {
                Text("Search commands, prompts, and history.")
            }
            Section {
                HotkeyRecorder(
                    title: SettingsRow.ask.title,
                    hotkey: editor.snapshot.askShortcut,
                    gesture: store.control(.ask)?.value ?? "",
                    binding: askChord,
                    check: { chord in try await editor.check { $0.askShortcut = Aria_Daemon_V1_Shortcut(.chord(chord)) }
                    }
                ) {
                    editor.set(\.askShortcut, to: Aria_Daemon_V1_Shortcut($0))
                }
                // Nothing to edit until the daemon sends its ask hotkey.
                .disabled(!editor.snapshot.hasAskShortcut)
                .settingsRow(.ask)
            } footer: {
                Text("Tap the Aria key to send. Tap again to cancel.")
            }
            if !editor.snapshot.prompts.entries.isEmpty {
                Section("Prompts") {
                    ForEach(editor.snapshot.prompts.entries, id: \.id) { entry in
                        ItemLink {
                            openPrompt(entry.id)
                        } label: {
                            PromptRow(entry: entry)
                        }
                    }
                }
            }
            HStack {
                Spacer()
                Button("Restore Defaults") {
                    editor.set(()) { _, edit in
                        edit.askShortcut = Aria_Daemon_V1_Shortcut(.combo(.shift))
                        edit.promptListShortcut = Aria_Daemon_V1_Shortcut(.combo(.command))
                    }
                }
                .disabled(editor.snapshot.holdsDefaultShortcuts)
            }
        }
    }
}

extension Aria_Daemon_V1_Settings {
    fileprivate var holdsDefaultShortcuts: Bool {
        askShortcut.storedBinding == .combo(.shift) && promptListShortcut.storedBinding == .combo(.command)
    }
}
