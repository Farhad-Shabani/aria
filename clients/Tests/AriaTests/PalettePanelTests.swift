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
        let existing = Set(NSApp.windows.map(\.windowNumber))
        let palette = PalettePanel(resignedKey: {}, pressed: { _ in false }, followsPointer: { _ in })
        try withExtendedLifetime(palette) {
            let window = try XCTUnwrap(
                NSApp.windows.first { !existing.contains($0.windowNumber) && !($0 is PaletteShadow) })
            XCTAssertFalse(window.isVisible)
            XCTAssertTrue(window.canBecomeKey)
            XCTAssertFalse(window.styleMask.contains(.nonactivatingPanel))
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
