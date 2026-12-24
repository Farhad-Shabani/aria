import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaletteScrollBarTests: XCTestCase {
    private struct Fixture: View {
        let height: CGFloat
        let isHidden: Bool

        var body: some View {
            ScrollView {
                Color.clear.frame(height: height).paletteScrollBar()
            }
            .scrollIndicators(isHidden ? .hidden : .automatic)
        }
    }

    func testABarThatShowsLaterIsNarrowToo() async throws {
        let host = NSHostingView(rootView: Fixture(height: 50, isHidden: true))
        let window = NSWindow(
            contentRect: NSRect(x: -10000, y: -10000, width: 200, height: 200), styleMask: .borderless,
            backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.orderBack(nil)
        host.layoutSubtreeIfNeeded()

        host.rootView = Fixture(height: 900, isHidden: true)
        host.layoutSubtreeIfNeeded()
        host.rootView = Fixture(height: 900, isHidden: false)
        let scroll = try XCTUnwrap(host.firstDescendant(NSScrollView.self))
        try await waitOnScreen { scroll.verticalScroller?.controlSize == .small }
    }
}
