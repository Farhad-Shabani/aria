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

    private func withPanel(
        pressed: @escaping @MainActor (NSEvent) -> Bool = { _ in false }, _ check: (NSWindow) throws -> Void
    ) throws {
        let existing = Set(NSApp.windows.map(\.windowNumber))
        let palette = PalettePanel(resignedKey: {}, pressed: pressed, followsPointer: { _ in })
        try withExtendedLifetime(palette) {
            try check(
                XCTUnwrap(
                    NSApp.windows.first { !existing.contains($0.windowNumber) && !($0 is PaletteShadow) }))
        }
    }

    func testThePaletteTakesApplicationFocusForDictation() throws {
        try withPanel { window in
            XCTAssertTrue(window.canBecomeKey)
            XCTAssertFalse(window.styleMask.contains(.nonactivatingPanel))
        }
    }

    func testAnInputMethodKeepsTabAndCommandEscapeWhileItComposes() throws {
        var presses = 0
        let pressed: @MainActor (NSEvent) -> Bool = { _ in
            presses += 1
            return true
        }
        try withPanel(pressed: pressed) { window in
            let editor = NSTextView(frame: NSRect(x: 0, y: 0, width: 100, height: 20))
            window.contentView?.addSubview(editor)
            XCTAssertTrue(window.makeFirstResponder(editor))
            for event in [Self.key("\t", []), Self.key("\u{1B}", .command, code: 53)] {
                presses = 0
                editor.setMarkedText(
                    "か", selectedRange: NSRange(location: 1, length: 0),
                    replacementRange: NSRange(location: NSNotFound, length: 0))
                window.sendEvent(event)
                XCTAssertEqual(presses, 0)
                editor.unmarkText()
                window.sendEvent(event)
                XCTAssertEqual(presses, 1)
            }
        }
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

    func testThePlaceholderTakesTheFieldsFont() {
        let field = FocusingTextField()
        field.hint = "Dictation"
        field.font = .preferredFont(forTextStyle: .headline)
        XCTAssertEqual(
            field.placeholderAttributedString?.attribute(.font, at: 0, effectiveRange: nil) as? NSFont,
            .preferredFont(forTextStyle: .headline))
    }
}

extension CALayer {
    fileprivate var firstCastingShadow: CALayer? {
        shadowPath != nil ? self : sublayers?.lazy.compactMap(\.firstCastingShadow).first
    }
}
