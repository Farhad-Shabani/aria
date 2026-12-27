import AppKit
import XCTest

@testable import Aria

@MainActor
final class DockPresenceTests: XCTestCase {
    private func window(_ style: NSWindow.StyleMask = .titled) -> NSWindow {
        let window = NSWindow(contentRect: .zero, styleMask: style, backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        addTeardownBlock { @MainActor in window.orderOut(nil) }
        return window
    }

    /// Says that it shows, since a test must not open a window.
    private final class ShownWindow: NSWindow {
        override var isVisible: Bool { true }
    }

    private final class ShownPanel: NSPanel {
        override var isVisible: Bool { true }
    }

    private func shownWindow(_ style: NSWindow.StyleMask = .titled) -> NSWindow {
        ShownWindow(contentRect: .zero, styleMask: style, backing: .buffered, defer: true)
    }

    func testOnlyAShownTitledWindowNeedsTheDockIcon() {
        XCTAssertTrue(DockPresence.needsDockIcon(windows: [shownWindow()]))
        XCTAssertFalse(DockPresence.needsDockIcon(windows: [window()]), "it is closed")
        let panel = ShownPanel(contentRect: .zero, styleMask: .titled, backing: .buffered, defer: true)
        XCTAssertFalse(DockPresence.needsDockIcon(windows: [panel, shownWindow(.borderless)]))
    }

    func testAShownWindowNeedsTheDockIconEvenUnderAKeyPanel() {
        let palette = NSPanel(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: true)
        XCTAssertEqual(
            DockPresence.policy(windows: [shownWindow()], keyWindow: palette, current: .accessory), .regular)
    }

    func testAMinimizedWindowKeepsTheDockIcon() {
        final class MinimizedWindow: NSWindow {
            override var isMiniaturized: Bool { true }
        }
        let minimized = MinimizedWindow(contentRect: .zero, styleMask: .titled, backing: .buffered, defer: true)
        XCTAssertTrue(DockPresence.needsDockIcon(windows: [minimized]))
    }

    func testAKeyPanelKeepsTheDockIconUntilItLetsGo() {
        let closed = window()
        let palette = NSPanel(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: true)
        XCTAssertEqual(DockPresence.policy(windows: [closed], keyWindow: palette, current: .regular), .regular)
        XCTAssertEqual(DockPresence.policy(windows: [closed], keyWindow: nil, current: .regular), .accessory)
    }

    func testAKeyPanelOverAnotherAppAddsNoDockIcon() {
        let palette = NSPanel(contentRect: .zero, styleMask: .borderless, backing: .buffered, defer: true)
        XCTAssertEqual(DockPresence.policy(windows: [], keyWindow: palette, current: .accessory), .accessory)
    }
}
