import XCTest

@testable import Aria

@MainActor
final class ModelUpgradeTests: XCTestCase {
    func testAnEngineWithAnUpgradeWaitingReadsAsDownloaded() {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].upgradeAvailable = true

        XCTAssertEqual(EngineDownload(of: inspection.sttChoices[0], in: inspection), .status("Downloaded"))
    }
}
