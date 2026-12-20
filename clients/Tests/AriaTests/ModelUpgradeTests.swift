import XCTest

@testable import Aria

@MainActor
final class ModelUpgradeTests: XCTestCase {
    func testAnEngineWithAnUpgradeWaitingReadsAsDownloaded() {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].upgradeAvailable = true

        XCTAssertEqual(EngineDownload(of: inspection.sttChoices[0], in: inspection), .status("Downloaded"))
    }

    func testAnUpgradeDoesNotPromiseSavingsWhenOldFilesMustStay() throws {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].label = "Parakeet"
        inspection.models[0].upgradeAvailable = true
        inspection.models[0].legacyBytes = 0

        let upgrade = try XCTUnwrap(SpeechModels(inspection).upgrade)
        XCTAssertEqual(upgrade.title, "A model upgrade is available")
        XCTAssertEqual(upgrade.detail, "Download \(ModelSize.text(10)) for the latest version.")
        let notice = try XCTUnwrap(ReleaseAnnouncement.current(for: SpeechModels(inspection)))
        XCTAssertEqual(notice.title, "Parakeet Upgrade")
        XCTAssertEqual(notice.summary, "Parakeet upgrade available")
        XCTAssertEqual(notice.detail, "Review in Dictation")
    }
}
