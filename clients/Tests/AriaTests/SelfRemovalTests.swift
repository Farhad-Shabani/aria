import XCTest

@MainActor
final class SelfRemovalTests: XCTestCase {
    func testOnlyTheCopyInTheLibraryRemovesItself() {
        let library = URL(filePath: NSHomeDirectory() + "/Library/Input Methods/AriaInputMethod.app/")
        let bundled = URL(filePath: "/Applications/Aria.app/Contents/Library/Input Methods/AriaInputMethod.app/")

        XCTAssertTrue(SelfRemoval.isInstalledCopy(library))
        XCTAssertFalse(SelfRemoval.isInstalledCopy(bundled))
    }

    func testOnlyTwoMissesInARowMeanAriaIsGone() async throws {
        var looks = [true, false, true, false, false, true]

        try await SelfRemoval.waitUntilMissing(checkingEvery: .milliseconds(1)) { looks.removeFirst() }

        XCTAssertEqual(looks, [true])
    }

    func testACopyThatIsMissingOrInTheTrashDoesNotCount() throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: root) }
        let kept = root.appending(path: "Applications/Aria.app")
        let trashed = root.appending(path: ".Trash/Aria.app")
        for copy in [kept, trashed] { try files.createDirectory(at: copy, withIntermediateDirectories: true) }

        XCTAssertTrue(SelfRemoval.isInstalled(at: [trashed, kept]))
        try files.removeItem(at: kept)
        XCTAssertFalse(SelfRemoval.isInstalled(at: [trashed, kept]))
    }
}
