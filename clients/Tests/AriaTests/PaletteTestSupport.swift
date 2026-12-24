import AppKit
import XCTest

extension XCTestCase {
    @MainActor
    func waitForViews(
        _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line
    ) async throws {
        for _ in 0..<200 where !condition() { try await Task.sleep(for: .milliseconds(10)) }
        XCTAssertTrue(condition(), file: file, line: line)
    }
}

extension NSView {
    func firstDescendant<Found: NSView>(_ type: Found.Type) -> Found? {
        (self as? Found) ?? subviews.lazy.compactMap { $0.firstDescendant(type) }.first
    }
}
