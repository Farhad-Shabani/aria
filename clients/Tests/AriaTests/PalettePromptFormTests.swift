import AppKit
import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PalettePromptFormTests: XCTestCase {
    private struct Host: View {
        @State var draft = PromptDraft()
        @FocusState var isNameFocused: Bool

        var body: some View {
            PalettePromptForm(draft: $draft, isNameFocused: $isNameFocused, chooseFile: {})
        }
    }

    func testTheFormFitsThePaletteWithoutScrolling() throws {
        let height =
            PalettePanel.size.height - PaletteBarMetrics.headerHeight - PaletteBarMetrics.paneGap
            - PaletteBarMetrics.barHeight
        let host = NSHostingView(rootView: Host())
        host.frame = NSRect(x: 0, y: 0, width: PalettePanel.size.width, height: height)
        let window = NSWindow(contentRect: host.frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.contentView = host
        let deadline = Date().addingTimeInterval(5)
        while host.firstDescendant(NSScrollView.self)?.documentView == nil, Date() < deadline {
            RunLoop.main.run(until: Date().addingTimeInterval(0.01))
        }
        host.layoutSubtreeIfNeeded()

        let form = try XCTUnwrap(host.firstDescendant(NSScrollView.self))
        let document = try XCTUnwrap(form.documentView).frame.height

        XCTAssertLessThanOrEqual(document, form.contentView.bounds.height)
    }
}
