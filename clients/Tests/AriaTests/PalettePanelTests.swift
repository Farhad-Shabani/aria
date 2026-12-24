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
        let (_, window) = try showInPalette(TextField("Ask a follow-up", text: .constant("")))
        XCTAssertTrue(window.canBecomeKey)
        XCTAssertFalse(window.styleMask.contains(.nonactivatingPanel))
    }

    func testOpenPaletteFollowsTheMacAppearance() async throws {
        let original = NSApp.appearance
        defer { NSApp.appearance = original }
        NSApp.appearance = NSAppearance(named: .aqua)
        let controller = AppDelegate().palette
        let (_, window) = try showInPalette(PaletteSearchField(controller: controller, placeholder: "Search"))
        window.contentView?.layoutSubtreeIfNeeded()
        let field = try XCTUnwrap(window.contentView?.firstDescendant(FocusingTextField.self))
        func hintBrightness() -> CGFloat? {
            let color = field.placeholderAttributedString?.attribute(.foregroundColor, at: 0, effectiveRange: nil)
            return (color as? NSColor)?.usingColorSpace(.sRGB)?.brightnessComponent
        }
        let panes = try XCTUnwrap(window.contentView?.firstDescendant(PalettePanesView.self))
        let shadow = try XCTUnwrap(
            window.childWindows?.first { $0 is PaletteShadow }?.contentView?.subviews.first?.layer?.firstCastingShadow)
        try await waitOnScreen { (hintBrightness() ?? 1) < 0.2 }
        let lightPanes = panes.subviews
        let lightShadow = shadow.shadowOpacity
        NSApp.appearance = NSAppearance(named: .darkAqua)
        try await waitOnScreen { (hintBrightness() ?? 0) > 0.8 }
        try await waitOnScreen { shadow.shadowOpacity > lightShadow }
        try await waitOnScreen { !panes.subviews.contains(where: lightPanes.contains) }
    }

    func testDictationLeavesTheCaretClearUntilTheLastWordsLand() throws {
        let field = FocusingTextField()
        field.setAccessibilityLabel("Follow-up")
        let (palette, window) = try showInPalette(FollowUp(field: field))
        window.contentView?.layoutSubtreeIfNeeded()
        if !window.isKeyWindow {
            let keyed = expectation(forNotification: NSWindow.didBecomeKeyNotification, object: window)
            wait(for: [keyed], timeout: 2)
        }
        XCTAssertTrue(field.window === window)
        XCTAssertTrue(window.isKeyWindow)
        XCTAssertNotNil(field.currentEditor())
        XCTAssertEqual(field.placeholderAttributedString?.string, "Ask a follow-up")
        let start = StatusEvents.dictation(.recording) { $0.route = .deliver }
        for end in [Aria_Daemon_V1_DictationStage.delivered, .failed, .cancelled, nil] {
            palette.apply(start)
            XCTAssertNil(field.placeholderAttributedString?.string)
            XCTAssertEqual(field.accessibilityLabel(), "Follow-up")
            field.hint = "Ask a follow-up"
            palette.apply(StatusEvents.dictation(.segmentDelivered))
            palette.apply(StatusEvents.dictation(.transcribing))
            XCTAssertNil(field.placeholderAttributedString?.string)
            palette.apply(end.map { StatusEvents.dictation($0) })
            XCTAssertEqual(field.placeholderAttributedString?.string, "Ask a follow-up")
        }
        palette.apply(StatusEvents.dictation(.recording) { $0.route = .transcriptOnly })
        XCTAssertEqual(field.placeholderAttributedString?.string, "Ask a follow-up")
        palette.apply(start)
        let editor = try XCTUnwrap(field.currentEditor())
        editor.string = "And Friday?"
        palette.apply(StatusEvents.dictation(.delivered))
        XCTAssertEqual(editor.string, "And Friday?")
    }

    func testTheShadowComesAndGoesWithThePaletteAndTakesNoClicks() async throws {
        let (palette, window) = try showInPalette(Text("Search"))
        let shadow = try XCTUnwrap(window.childWindows?.first)
        XCTAssertTrue(shadow.ignoresMouseEvents)
        for _ in 0..<2 {
            XCTAssertEqual(shadow.frame.midX, window.frame.midX)
            XCTAssertEqual(shadow.frame.midY, window.frame.midY)
            try await waitOnScreen {
                let list = CGWindowListCopyWindowInfo(.optionOnScreenBelowWindow, CGWindowID(window.windowNumber))
                guard let windows = list as? [[CFString: Any]] else { return false }
                return windows.contains { $0[kCGWindowNumber] as? Int == shadow.windowNumber }
            }
            palette.hide(returningTo: nil)
            XCTAssertFalse(shadow.isVisible)
            palette.show(Text("Search"))
        }
    }

    func testATitlesPlaceholderTakesItsFont() throws {
        let controller = AppDelegate().palette
        let (_, window) = try showInPalette(
            PaletteTitleField(controller: controller, placeholder: "Dictation", style: .headline))
        window.contentView?.layoutSubtreeIfNeeded()

        let field = try XCTUnwrap(window.firstResponder.flatMap { ($0 as? NSTextView)?.delegate as? FocusingTextField })
        let placeholder = try XCTUnwrap(field.placeholderAttributedString)
        XCTAssertEqual(
            placeholder.attribute(.font, at: 0, effectiveRange: nil) as? NSFont, .preferredFont(forTextStyle: .headline)
        )
    }

    private struct FollowUp: NSViewRepresentable {
        let field: FocusingTextField

        func makeNSView(context: Context) -> FocusingTextField { field }
        func updateNSView(_ field: FocusingTextField, context: Context) { field.hint = "Ask a follow-up" }
    }
}

extension CALayer {
    fileprivate var firstCastingShadow: CALayer? {
        shadowPath != nil ? self : sublayers?.lazy.compactMap(\.firstCastingShadow).first
    }
}
