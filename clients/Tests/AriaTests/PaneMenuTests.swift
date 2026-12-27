import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaneMenuTests: XCTestCase {
    /// Draws in a window that never opens.
    func testARowScrolledUnderTheListsNameKeepsItsWidth() throws {
        let rows = (0..<14).map { PaneMenuRow(id: $0, title: "Prompt \($0)") }
        let menu = PaneMenu(
            label: "Run Prompt", rows: rows, selected: 0, margins: .init(), back: {}, hover: { _ in }, choose: { _ in })
        let size = CGSize(width: 260, height: 200)
        let host = NSHostingView(rootView: menu.background(.black).frame(width: size.width, height: size.height))
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: .borderless, backing: .buffered, defer: true)
        window.isReleasedWhenClosed = false
        window.appearance = NSAppearance(named: .darkAqua)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        let scroll = try XCTUnwrap(descendants(host).compactMap { $0 as? NSScrollView }.first)
        scroll.contentView.scroll(to: CGPoint(x: 0, y: 14))
        host.layoutSubtreeIfNeeded()

        let image = try XCTUnwrap(host.bitmapImageRepForCachingDisplay(in: host.bounds))
        host.cacheDisplay(in: host.bounds, to: image)
        let scale = CGFloat(image.pixelsWide) / size.width
        let top = scroll.convert(scroll.bounds, to: host).minY
        func brightness(_ x: CGFloat) throws -> CGFloat {
            let color = image.colorAt(x: Int(x * scale), y: Int((top + 2) * scale))
            return try XCTUnwrap(color?.usingColorSpace(.sRGB)).brightnessComponent
        }
        XCTAssertEqual(try brightness(9), try brightness(200), accuracy: 0.02)
    }

    private func descendants(_ view: NSView) -> [NSView] { [view] + view.subviews.flatMap(descendants) }
}
