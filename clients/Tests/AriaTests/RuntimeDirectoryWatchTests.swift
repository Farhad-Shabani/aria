import Foundation
import XCTest

@testable import Aria

final class RuntimeDirectoryWatchTests: XCTestCase {
    private func temporaryDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        addTeardownBlock { try? FileManager.default.removeItem(at: directory) }
        return directory
    }

    func testTheWatchYieldsAsItStartsThenOnEachNewEntry() async throws {
        let directory = try temporaryDirectory()
        let changes = RuntimeDirectoryWatch.changes(of: directory)
        var iterator = changes.makeAsyncIterator()
        let started: Void? = await iterator.next()
        XCTAssertNotNil(started, "a socket bound before the watch began is looked for")

        FileManager.default.createFile(atPath: directory.appendingPathComponent("daemon.sock").path, contents: nil)

        let added: Void? = await iterator.next()
        XCTAssertNotNil(added)
    }

    func testAMissingDirectoryIsWatchedFromTheFolderAboveUntilItAppears() async throws {
        let parent = try temporaryDirectory()
        let directory = parent.appendingPathComponent("daemon")
        var iterator = RuntimeDirectoryWatch.changes(of: directory).makeAsyncIterator()
        let started: Void? = await iterator.next()
        XCTAssertNotNil(started)

        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)

        let appeared: Void? = await iterator.next()
        XCTAssertNotNil(appeared, "the folder appearing is a change")
        let after: Void? = await iterator.next()
        XCTAssertNil(after, "the watch ends, so a new one watches the folder itself")
    }

    func testADeletedDirectoryFinishesTheWatch() async throws {
        let directory = try temporaryDirectory()
        var iterator = RuntimeDirectoryWatch.changes(of: directory).makeAsyncIterator()
        let started: Void? = await iterator.next()
        XCTAssertNotNil(started)

        try FileManager.default.removeItem(at: directory)

        let next: Void? = await iterator.next()
        XCTAssertNil(next)
    }
}
