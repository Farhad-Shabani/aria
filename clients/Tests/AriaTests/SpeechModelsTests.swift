import XCTest

@testable import Aria

final class SpeechModelsTests: XCTestCase {
    private static func engine(
        _ id: String,
        settable: Bool = true,
        source: Aria_Setup_V1_ModelSource = .downloads
    ) -> Aria_Setup_V1_Choice {
        var engine = Aria_Setup_V1_Choice()
        engine.id = id
        engine.label = id.capitalized
        engine.settable = settable
        engine.modelSource = source
        return engine
    }

    private static func model(_ id: String, files: Aria_Setup_V1_ModelFiles, bytes: UInt64 = 250_000_000)
        -> Aria_Setup_V1_Model
    {
        var model = Aria_Setup_V1_Model()
        model.id = id
        model.engineID = id
        model.files = files
        model.sizeBytes = bytes
        return model
    }

    private static func mac(running current: String) -> Aria_Setup_V1_Inspection {
        var inspection = Aria_Setup_V1_Inspection()
        inspection.sttChoices = [
            engine("parakeet"),
            engine("moonshine"),
            engine("whisper-candle"),
            engine("nemotron"),
            engine("parakeet-mlx", settable: false, source: .fetchedOnFirstUse),
        ]
        inspection.models = [
            model("parakeet", files: .complete),
            model("moonshine", files: .absent),
            model("whisper-candle", files: .complete),
            model("nemotron", files: .external),
        ]
        inspection.defaults.sttEngineID = current
        return inspection
    }

    func testModelsOnYourMacComeFirstAndTheRestShowWhatTheyDownload() {
        let models = SpeechModels(Self.mac(running: "parakeet"))

        XCTAssertEqual(models.onMac.map(\.id), ["parakeet", "whisper-candle", "nemotron"])
        XCTAssertEqual(models.toDownload.map(\.id), ["moonshine"])
        XCTAssertEqual(models.model("moonshine")?.size, ModelSize.text(250_000_000))
    }

    func testAnInterruptedUpgradeKeepsTheOldModelAvailableOnThisMac() throws {
        var inspection = Self.mac(running: "parakeet")
        inspection.models[0].id = "speech-asset"
        inspection.models[0].label = "Parakeet"
        inspection.models[0].files = .partial
        inspection.models[0].legacyBytes = 750_000_000
        inspection.models[0].upgradeAvailable = true

        let models = SpeechModels(inspection)
        XCTAssertNil(models.currentDownload)
        XCTAssertTrue(models.onMac.contains { $0.id == "parakeet" })
        let upgrade = try XCTUnwrap(models.upgrade)
        XCTAssertEqual(upgrade.id, "speech-asset")
        XCTAssertTrue(upgrade.detail.contains("up to \(ModelSize.text(250_000_000))"))
        XCTAssertTrue(upgrade.detail.contains(ModelSize.text(500_000_000)))

        inspection.sttRunsOn = .server
        XCTAssertNil(SpeechModels(inspection).upgrade)
        inspection.sttRunsOn = .local
        inspection.defaults.sttEngineID = "moonshine"
        XCTAssertNil(SpeechModels(inspection).upgrade)
    }

    @MainActor
    func testThePickerHidesTheOldModelsUpgradeUntilASwitchFails() async {
        var inspection = Self.mac(running: "parakeet")
        inspection.models[0].label = "Parakeet"
        inspection.models[0].legacyBytes = 750_000_000
        inspection.models[0].upgradeAvailable = true
        let setup = SetupStatus()
        setup.show(inspection)
        let runner = SetupRunner()
        let change = SttEngineChange(
            effects: .init(run: { _, _ in throw SetupClientError.failed("offline") }), runner: runner)
        let picker = SpeechModelPicker(
            setup: setup, engineChange: change, download: ModelDownload(effects: .live, runner: runner))

        XCTAssertEqual(picker.upgradeRow?.progressLabel, "Downloading Parakeet")
        change.start("moonshine") {}
        XCTAssertNil(picker.upgradeRow)
        await eventually { !change.isRunning }
        XCTAssertEqual(picker.upgradeRow?.progressLabel, "Downloading Parakeet")
    }

    func testAModelSetupCantFetchShowsOnlyWhileItsCurrent() {
        XCTAssertNil(SpeechModels(Self.mac(running: "parakeet")).model("parakeet-mlx"))

        let mlx = SpeechModels(Self.mac(running: "parakeet-mlx"))
        XCTAssertNil(mlx.model("parakeet-mlx")?.size)
        XCTAssertEqual(mlx.onMac.map(\.id).last, "parakeet-mlx")
    }

    func testCurrentModelNeedingDownloadExposesItsDownload() {
        XCTAssertNil(SpeechModels(Self.mac(running: "parakeet")).currentDownload)

        var pending = Self.mac(running: "parakeet")
        pending.models[0].files = .absent
        pending.models[0].legacyBytes = 1_000
        let models = SpeechModels(pending)
        XCTAssertNil(models.upgrade)
        XCTAssertEqual(models.currentDownload?.id, "parakeet")
        XCTAssertEqual(models.currentDownload?.size, ModelSize.text(250_000_000))
    }
}
