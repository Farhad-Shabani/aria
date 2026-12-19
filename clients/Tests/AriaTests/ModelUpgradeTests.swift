import XCTest

@testable import Aria

@MainActor
final class ModelUpgradeTests: XCTestCase {
    func testSetupOffersAnUpgradeWithoutIncludingItInExpressDownloads() {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].upgradeAvailable = true
        inspection.models[0].downloadByDefault = false
        let choices = SetupState.plan(inspection, inspection.defaults)
        let express = SetupState.expressPlan(inspection, inspection.defaults)

        XCTAssertTrue(choices.contains { $0.id == "parakeet" })
        XCTAssertFalse(express.contains { $0.id == "parakeet" })
        XCTAssertEqual(EngineDownload(of: inspection.sttChoices[0], in: inspection), .status("Downloaded"))
    }

    func testAnUpgradeDoesNotPromiseSavingsWhenOldFilesMustStay() throws {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].label = "Parakeet"
        inspection.models[0].upgradeAvailable = true
        inspection.models[0].legacyBytes = 0

        let upgrade = try XCTUnwrap(SpeechModels(inspection).upgrade)
        XCTAssertEqual(upgrade.title, "A model update is available")
        XCTAssertEqual(upgrade.detail, "Download \(ModelSize.text(10)) for the latest version.")
        let notice = try XCTUnwrap(ReleaseAnnouncement.current(for: SpeechModels(inspection)))
        XCTAssertEqual(notice.summary, "Parakeet update available")
        XCTAssertEqual(notice.detail, "Review in Dictation")
    }
}
