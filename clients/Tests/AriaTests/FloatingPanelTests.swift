import AppKit
import XCTest

@testable import Aria

@MainActor
final class FloatingPanelTests: XCTestCase {
    func testOverlayStaysAbovePopupMenus() {
        let panel = FloatingPanel(width: 480, bottomMargin: 34).makePanel()
        XCTAssertFalse(panel.isVisible)
        XCTAssertGreaterThan(panel.level.rawValue, NSWindow.Level.popUpMenu.rawValue)
    }
}
