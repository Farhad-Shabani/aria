import XCTest

@testable import Aria

@MainActor
final class ModelUpgradeTests: XCTestCase {
    func testAnEngineWithAnUpgradeWaitingReadsAsDownloaded() {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].upgradeAvailable = true

        XCTAssertEqual(EngineDownload(of: inspection.sttChoices[0], in: inspection), .status("Downloaded"))
    }

    func testReplacingAnOlderModelPromisesAccuracyWhateverItsSize() throws {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].label = "Parakeet"
        inspection.models[0].files = .absent
        inspection.models[0].upgradeAvailable = true

        for legacyBytes: UInt64 in [0, 11, 2_500_000_000] {
            inspection.models[0].legacyBytes = legacyBytes
            let models = SpeechModels(inspection)
            let upgrade = try XCTUnwrap(models.upgrade)
            XCTAssertEqual(upgrade.title, "A new version of Parakeet is available")
            XCTAssertEqual(upgrade.detail, "Download \(ModelSize.text(10)) for even more accurate dictation.")
            let notice = try XCTUnwrap(ReleaseAnnouncement.current(for: models))
            XCTAssertEqual(notice.title, "New Parakeet Version")
            XCTAssertEqual(notice.detail, "Get even more accurate dictation")
            XCTAssertEqual(notice.summary, "Get even more accurate dictation with Parakeet")
        }
    }

    func testUpgradingACompleteModelPromisesOnlyFasterLoading() throws {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].label = "Parakeet"
        inspection.models[0].files = .complete
        inspection.models[0].upgradeAvailable = true

        let models = SpeechModels(inspection)
        let upgrade = try XCTUnwrap(models.upgrade)
        XCTAssertEqual(upgrade.title, "A new version of Parakeet is available")
        XCTAssertEqual(upgrade.detail, "Download \(ModelSize.text(10)) for even faster loading.")
        let notice = try XCTUnwrap(ReleaseAnnouncement.current(for: models))
        XCTAssertEqual(notice.title, "New Parakeet Version")
        XCTAssertEqual(notice.detail, "Get even faster loading")
        XCTAssertEqual(notice.summary, "Get even faster loading with Parakeet")
    }
}
