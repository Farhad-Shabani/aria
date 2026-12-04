import AppKit
import ServiceManagement
import SwiftUI

struct FinishSetupSettings: View {
    let items: [SetupItem]
    let download: ModelDownload
    let downloaded: @MainActor () async -> Void
    let health: SettingsHealth
    let open: (SettingsPane) -> Void

    var body: some View {
        Form {
            Section {
                ForEach(items, id: \.self) { item in
                    switch item {
                    case .backgroundService:
                        row(item) { Button("Open System Settings") { SMAppService.openSystemSettingsLoginItems() } }
                    case .settingsFileStopsStart, .settingsFileIgnored:
                        row(item) { Button("Open Settings File") { Task { await health.openSettingsFile() } } }
                    case .server:
                        row(item) { Button("Show Recognition") { open(.recognition) } }
                    case .speechModel(let id):
                        ModelDownloadRow(
                            id: id, title: item.title, detail: item.detail, download: download, downloaded: downloaded)
                    case .ariaKey(let state):
                        row(item) { Button("Open System Settings") { SetupClient.openPrivacySettings(for: state) } }
                    case .ariaKeyRemapped:
                        row(item) { Button("Open Keyboard Settings") { SetupClient.openKeyboard() } }
                    }
                }
            }
        }
    }

    private func row(_ item: SetupItem, @ViewBuilder action: () -> some View) -> some View {
        LabeledContent {
            action()
        } label: {
            Text(item.title)
            Text(markdown: item.detail)
        }
    }
}
