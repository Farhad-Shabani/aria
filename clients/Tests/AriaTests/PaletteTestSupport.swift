import AppKit
import XCTest

@testable import Aria

extension PaletteController {
    static func stub(
        history: HistoryState? = nil, chats: Chats? = nil, ask: PressController? = nil,
        systemTranscription: SystemTranscriptionStatus? = nil, unsaved: UnsavedTranscripts? = nil,
        transcriptChats: TranscriptChats? = nil, endedSessions: EndedSessions? = nil,
        dictation: PaletteDictation = PaletteDictation(),
        allSettings: AllSettings = .stub(), stats: StatsState? = nil, reader: TranscriptReader = .stub(),
        openSettings: @escaping @MainActor (SettingsPaneRequest.Destination?) -> Void = { _ in }
    ) -> PaletteController {
        let app = AppDelegate()
        return PaletteController(
            prompts: app.promptHotkeys, ask: ask ?? app.askShortcut,
            systemTranscription: systemTranscription ?? app.systemTranscriptionStatus,
            history: history ?? app.history, chats: chats ?? app.chats, unsaved: unsaved ?? app.unsavedTranscripts,
            endedSessions: endedSessions ?? app.endedSessions, transcriptChats: transcriptChats ?? app.transcriptChats,
            events: DaemonEvents(),
            setup: app.setupStatus, allSettings: allSettings, stats: stats ?? app.stats,
            announcements: app.announcements, reader: reader, openSettings: openSettings, openSetup: {},
            showLiveTranscript: { _ in }, willOpen: {}, delivered: { _ in },
            openedByShortcut: {}, dictation: dictation)
    }
}

extension CallPageModel {
    static func stub(
        reader: TranscriptReader = .stub(), chats: TranscriptChats = TranscriptChats(),
        results: @escaping (UInt64) async throws -> [PromptResult] = { _ in [] },
        chat: @escaping (ChatKey) async throws -> [HistoryItem] = { _ in [] }
    ) -> CallPageModel {
        CallPageModel(chats: chats, reader: reader, effects: .init(results: results, chat: chat))
    }
}

extension TranscriptReader {
    static func stub(
        read: @escaping (String) async throws -> SessionTranscript = { _ in
            throw DaemonFailure.refused(.unsavedTranscriptMissing)
        }
    ) -> TranscriptReader {
        TranscriptReader(
            effects: .init(read: read, rename: { _, _, _ in throw DaemonFailure.other }, announce: { _ in }))
    }
}

extension PaletteModel {
    mutating func receiveCodex() throws {
        let visit = try XCTUnwrap(catalogVisit)
        try receive(
            ModelCatalog.Group(
                .with {
                    $0.assistant.id = .codex
                    $0.assistant.name = "Codex"
                    $0.assistant.status = .ready
                    $0.sources = [.init()]
                }), from: visit)
    }
}

/// Takes the edit keys without the real clipboard.
final class EditSpy: NSTextView {
    private(set) var edits: [String] = []

    override func copy(_ sender: Any?) { edits.append("copy") }
    override func paste(_ sender: Any?) { edits.append("paste") }
    override func cut(_ sender: Any?) { edits.append("cut") }
    override func selectAll(_ sender: Any?) {
        edits.append("select all")
        super.selectAll(sender)
    }

    static func focused(in window: NSWindow) -> EditSpy {
        let editor = EditSpy(frame: NSRect(x: 0, y: 0, width: 100, height: 20))
        editor.string = "Maya"
        window.contentView?.addSubview(editor)
        window.makeFirstResponder(editor)
        return editor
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
    func firstDescendant<Found: NSView>(_ type: Found.Type) -> Found? {
        (self as? Found) ?? subviews.lazy.compactMap { $0.firstDescendant(type) }.first
    }
}
