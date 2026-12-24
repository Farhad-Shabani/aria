import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaletteEntryPageTests: XCTestCase {
    func testAnEntryTakesItsQuestionWhereSearchTakesText() async throws {
        let entry = HistoryItem(id: 1, created: .now, application: "Notes", text: "Merge the fix.", status: .success)
        let history = HistoryState(
            effects: .init(
                list: { _, _, _ in throw CancellationError() }, get: { _ in entry }, thread: { _ in [] },
                rename: { _, _ in throw CancellationError() }, renameChat: { _, _ in throw CancellationError() },
                delete: { _ in }, deleteChat: { _ in }, clear: { throw CancellationError() },
                regenerate: { _ in throw CancellationError() }, copy: { _ in true }))
        let controller = paletteController(history: history, chats: AppDelegate().chats)
        controller.model.open(entry: 1)
        history.select(1)
        let window = try showInPalette(
            PaletteEntryPage(controller: controller, history: history)
                .frame(width: PalettePanel.size.width, height: PalettePanel.size.height)
        ).window
        try await waitOnScreen { history.detail != nil }

        let field = try XCTUnwrap(window.contentView?.firstDescendant(FocusingTextField.self))
        try await waitOnScreen { field.hint == "Ask about this dictation" && field.isEnabled }
        XCTAssertGreaterThan(
            field.convert(field.bounds, to: nil).minY, PalettePanel.size.height - PaletteBarMetrics.headerHeight)
    }
}
