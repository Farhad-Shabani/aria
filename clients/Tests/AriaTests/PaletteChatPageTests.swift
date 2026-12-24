import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaletteChatPageTests: XCTestCase {
    private static let key = ChatKey(assistantID: .claudeCode, name: "Release")
    private static let longReply = String(repeating: "A long reply. ", count: 400)

    func testANewQuestionRestsUnderTheFieldAndItsReplyLeavesItThere() async throws {
        let page = try await open([ChatPage(asks: (1...8).map { ask($0) })])
        XCTAssertTrue(page.chats.send("Who should test it?"))
        try await waitOnScreen { page.isAtRest("Who should test it?") }

        try await waitOnScreen { page.chats.shown?.asks.last?.ticket == 7 }
        page.chats.apply(
            .with {
                $0.ticket = 7
                $0.stage = .replied
                $0.text = Self.longReply
                $0.historyEntryID = 60
            })
        try await waitOnScreen { page.chats.takesFollowUp }
        try await Task.sleep(for: .milliseconds(300))
        XCTAssertTrue(page.isAtRest("Who should test it?"))
    }

    func testAChatOpensUnderTheEndOfTheExchangeBefore() async throws {
        let previous = "Two fixes went in."
        let page = try await open([ChatPage(asks: [ask(1, reply: previous), ask(2, reply: Self.longReply)])])
        try await waitOnScreen { page.isAtRest(question(2)) && page.isInView(previous) }
        XCTAssertFalse(page.isInView(question(1)))
    }

    func testALongChatOpensOnItsNewestQuestion() async throws {
        let line = "Two fixes: aria-stt no longer drops words after a long pause, and models load faster. "
        for (count, lines) in [(20, 90), (50, 36)] {
            let reply = String(repeating: line, count: lines)
            let asks = (1...count).map {
                ask(UInt64($0), question: $0 == count ? "The newest?" : "Before", reply: reply)
            }
            let page = try await open([ChatPage(asks: asks, older: 60)])
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertTrue(page.isAtRest("The newest?"), "\(count) asks, \(lines) lines")
        }
    }

    func testGoingBackToAQuestionLeavesItClearOfTheFade() async throws {
        let page = try await open([longPage(1...3)])
        try await waitOnScreen { page.isAtRest(question(3)) }
        try await page.pressUp(3, spacing: .milliseconds(400))
        try await waitOnScreen { page.isAtRest(question(2)) }
    }

    func testOlderAsksComeInAboveTheNewest() async throws {
        let page = try await open([
            ChatPage(asks: [ask(8)], older: 8), ChatPage(asks: (1...7).map { ask($0) }),
        ])
        try await waitOnScreen { page.chats.shown?.asks.count == 8 }
        try await waitOnScreen { page.isAtRest(question(8)) }
    }

    func testTheKeysReadOlderAsksAndStayOnTheOneTheyReached() async throws {
        for reduceMotion in [false, true] {
            let page = try await open(
                [longPage(5...8, older: 5), ChatPage(asks: (1...4).map { ask($0) })],
                reduceMotion: reduceMotion)
            try await waitOnScreen { page.isAtRest(question(8)) }
            XCTAssertEqual(page.chats.shown?.asks.count, 4, "none are read until the oldest is near")
            try await page.pressUp(7, spacing: .milliseconds(200))
            try await waitOnScreen { page.chats.shown?.asks.count == 8 }
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertTrue(page.isInView(question(5)), "reduceMotion: \(reduceMotion)")
        }
    }

    func testAReaderStaysWhereTheyScrolledAsOlderAsksComeIn() async throws {
        for hasSelection in [false, true] {
            let page = try await open([longPage(5...8, older: 5), longPage(1...4)])
            try await waitOnScreen { page.isAtRest(question(8)) }
            if hasSelection {
                try await page.pressUp(1, spacing: .milliseconds(300))
            }
            // Inside the oldest reply, so its question is out of view above.
            try await page.wheel(to: 200)
            let place = try XCTUnwrap(page.frames(of: question(5)).first)
            XCTAssertEqual(page.chats.shown?.asks.count, 4)
            page.liftWheel()
            try await waitOnScreen { page.chats.shown?.asks.count == 8 }
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertEqual(try XCTUnwrap(page.frames(of: question(5)).first).minY, place.minY, accuracy: 1)
        }
    }

    func testAKeyBringsBackAMessageTheReaderScrolledAway() async throws {
        let page = try await open([longPage(1...3)])
        try await waitOnScreen { page.isAtRest(question(3)) }
        try await page.wheel(to: page.scroll.contentView.bounds.minY + 400)
        page.liftWheel()
        XCTAssertFalse(page.isInView(question(3)))
        try await page.pressUp(1, spacing: .zero)
        try await waitOnScreen { page.isAtRest(question(3)) }
    }

    func testARunningAskRestsOnceItsHistoryComesInAboveIt() async throws {
        let running = Aria_Daemon_V1_PendingAsk.with {
            $0.ticket = 7
            $0.text = "Who should test it?"
            $0.running = true
        }
        let page = try await open(
            [longPage(5...8, older: 5), ChatPage(asks: (1...4).map { ask($0) })],
            pending: [running], historyDelay: .milliseconds(150))
        try await waitOnScreen { (page.chats.shown?.asks.count ?? 0) > 1 }
        try await Task.sleep(for: .milliseconds(900))
        XCTAssertTrue(page.isAtRest("Who should test it?"))
        try await page.wheel(to: 0)
        page.liftWheel()
        try await waitOnScreen { page.chats.shown?.asks.count == 9 }
    }

    func testAFirstQuestionKeepsItsQuoteInViewAboveALongReply() async throws {
        let page = try await open([ChatPage(asks: [ask(1, reply: Self.longReply)], quote: "Lunch plans")])
        try await Task.sleep(for: .milliseconds(400))
        let quote = try XCTUnwrap(page.frames(of: "Lunch plans").first)
        let gap = try XCTUnwrap(page.pane).maxY - quote.maxY
        XCTAssertTrue((0..<30).contains(gap))
    }

    func testTheKeysReachMessagesFarAboveTheNewest() async throws {
        let page = try await open([longPage(1...8)])
        try await waitOnScreen { page.isAtRest(question(8)) }
        try await page.pressUp(3, spacing: .milliseconds(20))
        try await waitOnScreen { page.isInView(question(7)) }
        try await Task.sleep(for: .milliseconds(400))
        XCTAssertTrue(page.isInView(question(7)))
    }

    func testTheKeysReachAReplyUnderATallQuestion() async throws {
        let tall = String(repeating: "A line of the question.\n", count: 60)
        for reduceMotion in [false, true] {
            let page = try await open(
                [ChatPage(asks: [ask(1), ask(2, question: tall, reply: "Yes."), ask(3), ask(4)])],
                reduceMotion: reduceMotion)
            try await waitOnScreen { page.isAtRest(question(4)) }
            try await page.pressUp(4, spacing: .milliseconds(20))
            try await waitOnScreen { page.isInView("Yes.") }
            try await Task.sleep(for: .milliseconds(400))
            XCTAssertTrue(page.isInView("Yes."), "reduceMotion: \(reduceMotion)")
        }
    }

    @MainActor
    private struct Page {
        let controller: PaletteController
        let chats: Chats
        let window: NSWindow

        func pressUp(_ count: Int, spacing: Duration) async throws {
            for _ in 0..<count {
                controller.model.messageSelection.move(by: -1, extending: false, in: chats.shown!.asks)
                if spacing > .zero { try await Task.sleep(for: spacing) }
            }
        }

        /// Under the end of the exchange before it, and clear of the fade over that.
        func isAtRest(_ text: String) -> Bool {
            guard let frame = frames(of: text).first, let pane else { return false }
            return (50..<90).contains(pane.maxY - frame.maxY)
        }

        func isInView(_ text: String) -> Bool {
            guard let pane else { return false }
            return frames(of: text).contains { pane.contains($0) }
        }

        var scroll: NSScrollView { window.contentView!.firstDescendant(NSScrollView.self)! }

        /// Scrolls as a trackpad does, a step at a time, with the fingers still down after.
        func wheel(to y: CGFloat) async throws {
            turnWheel(by: 0, phase: 1)
            for _ in 0..<200 where abs(scroll.contentView.bounds.minY - y) > 1 {
                let distance = min(max(scroll.contentView.bounds.minY - y, -300), 300)
                turnWheel(by: Int32(distance.rounded()), phase: 2)
                try await Task.sleep(for: .milliseconds(12))
            }
        }

        func liftWheel() { turnWheel(by: 0, phase: 4) }

        /// `phase` is a `CGScrollPhase`: 1 as the fingers land, 2 as they move, 4 as they lift.
        private func turnWheel(by distance: Int32, phase: Int64) {
            let event = CGEvent(
                scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: distance, wheel2: 0, wheel3: 0)!
            event.setIntegerValueField(.scrollWheelEventScrollPhase, value: phase)
            event.setIntegerValueField(.scrollWheelEventIsContinuous, value: 1)
            scroll.scrollWheel(with: NSEvent(cgEvent: event)!)
        }

        var pane: CGRect? {
            window.contentView?.firstDescendant(NSScrollView.self).map {
                window.convertToScreen($0.convert($0.bounds, to: nil))
            }
        }

        /// SwiftUI gives each selectable text its own view, but not the text, so its width tells which it is.
        func frames(of text: String) -> [CGRect] {
            let width = (text as NSString).size(withAttributes: [.font: NSFont.preferredFont(forTextStyle: .body)])
                .width
            func search(_ view: NSView) -> [NSView] {
                view.className.contains("TextInteraction") && abs(view.bounds.width - width) < 1
                    ? [view] : view.subviews.flatMap(search)
            }
            return window.contentView.map(search)?.map { window.convertToScreen($0.convert($0.bounds, to: nil)) } ?? []
        }
    }

    /// Opens the chat page on saved `pages`, newest first.
    private func open(
        _ pages: [ChatPage], reduceMotion: Bool = false, pending: [Aria_Daemon_V1_PendingAsk] = [],
        historyDelay: Duration = .zero
    ) async throws -> Page {
        var pages = pages
        let chats = Chats(
            effects: .init(
                resolve: { throw CancellationError() }, start: { _, _, _, _, _ in throw CancellationError() },
                ask: { _, _, _, _, _ in 7 }, cancel: { _ in },
                read: { _, _ in
                    try await Task.sleep(for: historyDelay)
                    return pages.removeFirst()
                },
                pending: { _ in pending }))
        chats.keepsHistory = true
        let history = AppDelegate().history
        let controller = paletteController(history: history, chats: chats)
        chats.open(Self.key, folder: "/tmp/app")
        controller.model.openChat()
        let window = try showInPalette(
            PaletteChatPage(controller: controller, chats: chats, history: history)
                .frame(width: PalettePanel.size.width, height: PalettePanel.size.height)
                .environment(\._accessibilityReduceMotion, reduceMotion)
        ).window
        try await waitOnScreen {
            chats.shown?.asks.isEmpty == false && window.contentView?.firstDescendant(NSScrollView.self) != nil
        }
        return Page(controller: controller, chats: chats, window: window)
    }

    /// No two as wide, for `frames(of:)`.
    private func question(_ id: UInt64) -> String { "Why" + String(repeating: " so", count: Int(id)) }

    private func longPage(_ ids: ClosedRange<UInt64>, older: UInt64? = nil) -> ChatPage {
        ChatPage(asks: ids.map { ask($0, reply: Self.longReply) }, older: older)
    }

    private func ask(_ id: UInt64, question: String? = nil, reply: String = "Two fixes went in.") -> HistoryItem {
        HistoryItem(
            id: id, kind: .ask(reply: reply), created: Date(timeIntervalSince1970: Double(id)), chat: Self.key,
            text: question ?? self.question(id), status: .success)
    }
}
