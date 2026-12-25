import AppKit
import XCTest

@testable import Aria

extension PaletteController {
    static func stub(
        history: HistoryState? = nil, chats: Chats? = nil, ask: PressController? = nil,
        dictation: PaletteDictation = PaletteDictation(),
        allSettings: AllSettings = .stub(),
        openSettings: @escaping @MainActor (SettingsPaneRequest.Destination?) -> Void = { _ in }
    ) -> PaletteController {
        let app = AppDelegate()
        return PaletteController(
            prompts: app.promptHotkeys, ask: ask ?? app.askShortcut, systemTranscription: app.systemTranscriptionStatus,
            history: history ?? app.history, chats: chats ?? app.chats, unsaved: app.unsavedTranscripts,
            events: DaemonEvents(),
            setup: app.setupStatus, allSettings: allSettings,
            announcements: app.announcements, openSettings: openSettings, openSetup: {}, delivered: { _ in },
            openedByShortcut: {}, dictation: dictation)
    }
}

extension XCTestCase {
    static func key(
        _ characters: String, _ modifiers: NSEvent.ModifierFlags, code: UInt16 = 0, isRepeat: Bool = false
    ) -> NSEvent {
        NSEvent.keyEvent(
            with: .keyDown, location: .zero, modifierFlags: modifiers, timestamp: 0, windowNumber: 0, context: nil,
            characters: characters, charactersIgnoringModifiers: characters, isARepeat: isRepeat, keyCode: code)!
    }

    @MainActor
    func waitForViews(
        _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        for _ in 0..<200 where !condition() { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertTrue(condition(), file: file, line: line)
    }
}

extension NSView {
    var texts: [String] {
        ((self as? NSTextField).map { [$0.stringValue] } ?? []) + subviews.flatMap(\.texts)
    }

    func firstDescendant<Found: NSView>(_ type: Found.Type) -> Found? {
        (self as? Found) ?? subviews.lazy.compactMap { $0.firstDescendant(type) }.first
    }
}
