import XCTest

@testable import Aria

@MainActor
final class InputMethodInstallerTests: XCTestCase {
    func testMacOSIsAskedOnlyOnce() {
        typealias Installer = InputMethodInstaller
        XCTAssertEqual(Installer.nextStep(isEnabled: false, isSelected: false, hasAsked: false), .enable)
        XCTAssertEqual(Installer.nextStep(isEnabled: false, isSelected: false, hasAsked: true), .awaitApproval)
        XCTAssertEqual(Installer.nextStep(isEnabled: true, isSelected: false, hasAsked: true), .select)
        XCTAssertEqual(Installer.nextStep(isEnabled: true, isSelected: true, hasAsked: true), .done)
    }

    func testAnUpdateReplacesAnOlderCopyOnce() throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appending(path: UUID().uuidString)
        defer { try? files.removeItem(at: root) }
        let bundled = root.appending(path: "bundled.app")
        let installed = root.appending(path: "Input Methods/installed.app")
        try files.createDirectory(at: bundled, withIntermediateDirectories: true)
        try Data("new".utf8).write(to: bundled.appending(path: "binary"))
        try files.createDirectory(at: installed, withIntermediateDirectories: true)
        try Data("old".utf8).write(to: installed.appending(path: "binary"))
        try Data("old".utf8).write(to: installed.appending(path: "dropped"))

        XCTAssertTrue(try InputMethodInstaller.update(installed, from: bundled))
        XCTAssertFalse(try InputMethodInstaller.update(installed, from: bundled))

        XCTAssertTrue(files.contentsEqual(atPath: bundled.path, andPath: installed.path))
        XCTAssertEqual(
            try files.contentsOfDirectory(atPath: installed.deletingLastPathComponent().path), ["installed.app"])
    }
}
