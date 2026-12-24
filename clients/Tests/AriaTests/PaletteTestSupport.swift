import SwiftUI
import XCTest

@testable import Aria

extension XCTestCase {
    /// Shows `content` in a palette panel until the test ends.
    @MainActor
    func showInPalette(_ content: some View) throws -> (panel: PalettePanel, window: NSWindow) {
        let previous = NSWorkspace.shared.frontmostApplication
        let existing = Set(NSApp.windows.map(\.windowNumber))
        let panel = PalettePanel(
            events: DaemonEvents(), resignedKey: {}, pressed: { _ in false }, followsPointer: { _ in })
        addTeardownBlock { @MainActor in panel.hide(returningTo: previous) }
        panel.show(content)
        let window = try XCTUnwrap(
            NSApp.windows.first { !existing.contains($0.windowNumber) && $0 is NSPanel && $0.isVisible })
        return (panel, window)
    }

    @MainActor
    func paletteController(history: HistoryState, chats: Chats) -> PaletteController {
        let app = AppDelegate()
        return PaletteController(
            prompts: app.promptHotkeys, ask: app.askShortcut, systemTranscription: app.systemTranscriptionStatus,
            history: history, chats: chats, unsaved: app.unsavedTranscripts, events: DaemonEvents(),
            setup: app.setupStatus, settingsHealth: app.settingsHealth, announcements: app.announcements,
            openSettings: { _ in }, openSetup: {}, delivered: { _ in }, openedByShortcut: {})
    }

    @MainActor
    func waitOnScreen(
        _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        for _ in 0..<1000 where !condition() { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertTrue(condition(), file: file, line: line)
    }
}

extension NSView {
    func firstDescendant<Found: NSView>(_ type: Found.Type) -> Found? {
        (self as? Found) ?? subviews.lazy.compactMap { $0.firstDescendant(type) }.first
    }
}
