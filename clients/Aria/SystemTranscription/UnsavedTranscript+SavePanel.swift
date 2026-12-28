import AppKit
import UniformTypeIdentifiers

extension UnsavedTranscript {
    @MainActor func savePanel() -> NSSavePanel {
        let panel = NSSavePanel()
        panel.nameFieldStringValue = path.lastPathComponent
        panel.allowedContentTypes = [.plainText]
        panel.canCreateDirectories = true
        return panel
    }
}
