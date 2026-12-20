import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PalettePanelTests: XCTestCase {
    func testRestoringFocusPlacesTheCaretAfterUnicodeButKeepsAnActiveSelection() throws {
        let panel = NSPanel(
            contentRect: NSRect(x: -10000, y: -10000, width: 300, height: 40),
            styleMask: .titled, backing: .buffered, defer: false)
        panel.isReleasedWhenClosed = false
        defer { panel.close() }
        let field = FocusingTextField()
        field.stringValue = "a𝄞b"
        panel.contentView = field
        panel.orderBack(nil)
        panel.makeFirstResponder(nil)

        field.restoreFocus()
        let editor = try XCTUnwrap(field.currentEditor())
        XCTAssertEqual(editor.selectedRange, NSRange(location: 4, length: 0))

        editor.selectedRange = NSRange(location: 1, length: 2)
        field.restoreFocus()
        XCTAssertEqual(editor.selectedRange, NSRange(location: 1, length: 2))
    }

    func testThePaletteTakesApplicationFocusForDictation() throws {
        let previous = NSWorkspace.shared.frontmostApplication
        let existing = Set(NSApp.windows.map(\.windowNumber))
        let palette = PalettePanel(
            events: DaemonEvents(), resignedKey: {}, pressed: { _ in false }, followsPointer: { _ in })
        defer { palette.hide(returningTo: previous) }
        palette.show(TextField("Ask a follow-up", text: .constant("")))
        let window = try XCTUnwrap(
            NSApp.windows.first { !existing.contains($0.windowNumber) && $0 is NSPanel && $0.isVisible })
        XCTAssertTrue(window.canBecomeKey)
        XCTAssertFalse(window.styleMask.contains(.nonactivatingPanel))
    }

    func testDictationLeavesTheCaretClearUntilTheLastWordsLand() throws {
        let previous = NSWorkspace.shared.frontmostApplication
        let palette = PalettePanel(
            events: DaemonEvents(), resignedKey: {}, pressed: { _ in false }, followsPointer: { _ in })
        defer { palette.hide(returningTo: previous) }
        let field = FocusingTextField()
        field.setAccessibilityLabel("Follow-up")
        palette.show(FollowUp(field: field))
        wait(
            for: [
                XCTNSPredicateExpectation(
                    predicate: NSPredicate { _, _ in
                        field.window?.isKeyWindow == true && field.currentEditor() != nil
                    }, object: nil)
            ], timeout: 2)
        XCTAssertEqual(field.placeholderString, "Ask a follow-up")
        let start = StatusEvents.dictation(.recording) { $0.route = .deliver }
        for end in [Aria_Daemon_V1_DictationStage.delivered, .failed, .cancelled, nil] {
            palette.apply(start)
            XCTAssertNil(field.placeholderString)
            XCTAssertEqual(field.accessibilityLabel(), "Follow-up")
            field.hint = "Ask a follow-up"
            palette.apply(StatusEvents.dictation(.segmentDelivered))
            palette.apply(StatusEvents.dictation(.transcribing))
            XCTAssertNil(field.placeholderString)
            palette.apply(end.map { StatusEvents.dictation($0) })
            XCTAssertEqual(field.placeholderString, "Ask a follow-up")
        }
        palette.apply(StatusEvents.dictation(.recording) { $0.route = .transcriptOnly })
        XCTAssertEqual(field.placeholderString, "Ask a follow-up")
        palette.apply(start)
        let editor = try XCTUnwrap(field.currentEditor())
        editor.string = "And Friday?"
        palette.apply(StatusEvents.dictation(.delivered))
        XCTAssertEqual(editor.string, "And Friday?")
    }

    private struct FollowUp: NSViewRepresentable {
        let field: FocusingTextField

        func makeNSView(context: Context) -> FocusingTextField { field }
        func updateNSView(_ field: FocusingTextField, context: Context) { field.hint = "Ask a follow-up" }
    }
}
