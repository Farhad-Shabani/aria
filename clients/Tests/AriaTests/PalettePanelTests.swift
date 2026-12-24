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
        let (_, window) = try show(TextField("Ask a follow-up", text: .constant("")))
        XCTAssertTrue(window.canBecomeKey)
        XCTAssertFalse(window.styleMask.contains(.nonactivatingPanel))
    }

    func testTheLookFollowsTheMacAppearance() async throws {
        let host = NSHostingView(
            rootView: PaletteSearchField(controller: AppDelegate().palette, placeholder: "Search"))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 300, height: 40), styleMask: .borderless,
            backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.orderBack(nil)
        host.layoutSubtreeIfNeeded()
        let field = try XCTUnwrap(host.firstDescendant(FocusingTextField.self))
        func hintBrightness() -> CGFloat? {
            let color = field.placeholderAttributedString?.attribute(.foregroundColor, at: 0, effectiveRange: nil)
            return (color as? NSColor)?.usingColorSpace(.sRGB)?.brightnessComponent
        }
        let panes = PalettePanesView()
        host.addSubview(panes)
        let shadow = PaletteShadow()
        let shadowLayer = try XCTUnwrap(shadow.contentView?.subviews.first?.layer?.firstCastingShadow)
        func wear(_ appearance: NSAppearance.Name) {
            for window in [window, shadow] { window.appearance = NSAppearance(named: appearance) }
        }

        wear(.aqua)
        try await waitForViews { (hintBrightness() ?? 1) < 0.2 }
        let lightPanes = panes.subviews
        let lightShadow = shadowLayer.shadowOpacity
        wear(.darkAqua)
        try await waitForViews { (hintBrightness() ?? 0) > 0.8 }
        XCTAssertGreaterThan(shadowLayer.shadowOpacity, lightShadow)
        XCTAssertFalse(panes.subviews.contains(where: lightPanes.contains))
    }

    func testDictationLeavesTheCaretClearUntilTheLastWordsLand() throws {
        let field = FocusingTextField()
        field.setAccessibilityLabel("Follow-up")
        let (palette, window) = try show(FollowUp(field: field))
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

    func testThePlaceholderTakesTheFieldsFont() {
        let field = FocusingTextField()
        field.hint = "Dictation"
        field.font = .preferredFont(forTextStyle: .headline)
        XCTAssertEqual(
            field.placeholderAttributedString?.attribute(.font, at: 0, effectiveRange: nil) as? NSFont,
            .preferredFont(forTextStyle: .headline))
    }

    private func show(_ content: some View) throws -> (PalettePanel, NSWindow) {
        let previous = NSWorkspace.shared.frontmostApplication
        let existing = Set(NSApp.windows.map(\.windowNumber))
        let palette = PalettePanel(
            events: DaemonEvents(), resignedKey: {}, pressed: { _ in false }, followsPointer: { _ in })
        addTeardownBlock { @MainActor in palette.hide(returningTo: previous) }
        palette.show(content)
        let window = try XCTUnwrap(
            NSApp.windows.first { !existing.contains($0.windowNumber) && $0 is NSPanel && $0.isVisible })
        return (palette, window)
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
