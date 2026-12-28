import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class TranscriptTabsTests: XCTestCase {
    private func result(_ id: UInt64, _ name: String = "Note") -> PromptResult {
        PromptResult(id: id, created: .now, promptName: name, text: "Ship.")
    }

    func testTheNoteOnScreenGivesWayToItsResultAndAChosenTabStays() {
        var tabs = TranscriptTabs()
        XCTAssertEqual(tabs.current, .transcript)
        tabs.note = "Note"
        XCTAssertEqual(tabs.items.map(\.title), ["Note", "Transcript"])
        XCTAssertEqual(tabs.current, .note)

        tabs.show(results: [result(5)])
        tabs.note = nil
        XCTAssertEqual(tabs.current, .result(5))

        tabs.choose(.transcript)
        tabs.show(results: [result(6, "Follow-Up"), result(5)])
        XCTAssertEqual(tabs.current, .transcript, "nobody is moved while reading")
        XCTAssertEqual(tabs.items.map(\.title), ["Note", "Follow-Up", "Transcript"])
    }

    func testStepsGoAroundAndTheChatIsATab() {
        var tabs = TranscriptTabs()
        XCTAssertNil(tabs.tab(by: 1), "one tab has nowhere to go")
        tabs.show(results: [result(5)])
        tabs.hasChat = true
        XCTAssertEqual(tabs.tab(by: 1), .transcript)
        XCTAssertEqual(tabs.tab(by: -1), .chat)
        tabs.choose(.chat)
        XCTAssertEqual(tabs.tab(by: 1), .result(5))
        tabs.hasChat = false
        XCTAssertEqual(tabs.current, .result(5), "its tab went")
    }

    func testTheSelectedTabStaysInSightAsResultsArriveAndKeysWrapAround() async throws {
        for width in [PaneLayout.call.size.width - 28, PaneLayout.palette.size.width - 2 * PaletteBarMetrics.leading] {
            var tabs = TranscriptTabs()
            tabs.hasChat = true
            tabs.choose(.chat)
            func strip() -> some View {
                TranscriptTabPills(tabs: tabs) { _ in }.frame(width: width)
            }
            let host = NSHostingView(rootView: strip())
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: width, height: PaneMetrics.pillHeight),
                styleMask: .borderless, backing: .buffered, defer: true)
            window.contentView = host
            host.layoutSubtreeIfNeeded()
            let scroll = try XCTUnwrap(host.firstDescendant(NSScrollView.self))
            let row = try XCTUnwrap(scroll.documentView)
            func showsChat() -> Bool {
                host.layoutSubtreeIfNeeded()
                return row.bounds.width > width && abs(scroll.documentVisibleRect.maxX - row.bounds.maxX) < 1
            }

            tabs.show(results: (1...20).map { result($0) })
            host.rootView = strip()
            try await waitForViews { showsChat() }

            tabs.choose(try XCTUnwrap(tabs.tab(by: 1)))
            host.rootView = strip()
            try await waitForViews {
                host.layoutSubtreeIfNeeded()
                return abs(scroll.documentVisibleRect.minX) < 1
            }

            tabs.choose(try XCTUnwrap(tabs.tab(by: -1)))
            host.rootView = strip()
            try await waitForViews { showsChat() }
            XCTAssertFalse(window.isVisible)
        }
    }
}
