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
            effects: .init(run: { _, _, _ in throw SetupClientError.failed("offline") }), runner: runner)
        let picker = SpeechModelPicker(
            setup: setup, engineChange: change, download: ModelDownload(effects: .live, runner: runner),
            language: "en", waiting: nil, offer: nil, note: nil)

        XCTAssertEqual(picker.upgradeRow?.progressLabel, "Downloading Parakeet")
        change.start("moonshine") {}
        XCTAssertNil(picker.upgradeRow)
        await eventually { !change.isRunning }
        XCTAssertEqual(picker.upgradeRow?.progressLabel, "Downloading Parakeet")
    }

    static func speaking(
        _ languages: [String: ([String], detects: Bool)], running current: String, language: String
    ) -> Aria_Setup_V1_Inspection {
        var inspection = mac(running: current)
        inspection.sttLanguage = language
        for index in inspection.sttChoices.indices {
            guard let (codes, detects) = languages[inspection.sttChoices[index].id] else { continue }
            inspection.sttChoices[index].languages.codes = codes
            inspection.sttChoices[index].languages.detects = detects
        }
        return inspection
    }

    static let mixed: [String: ([String], detects: Bool)] = [
        "parakeet": (["de", "en", "fr"], true), "moonshine": (["en"], false), "whisper-candle": (["en", "ja"], true),
    ]

    func testALanguageOffersOnlyTheModelsThatUnderstandIt() {
        let models = SpeechModels(Self.speaking(Self.mixed, running: "moonshine", language: "en"))
        func offered(_ language: String) -> Set<String> { Set(models.offering(language).models.map(\.id)) }

        XCTAssertEqual(offered("de-AT"), ["parakeet", "nemotron"])
        XCTAssertEqual(offered("auto"), ["parakeet", "whisper-candle", "nemotron"])
        XCTAssertEqual(
            models.languageChoices(including: "en-us").last, "en-us", "a saved code that isn't listed still shows")
    }

    func testASavedLanguageTheCurrentModelLacksSaysWhatToChooseInstead() {
        let models = SpeechModels(Self.speaking(Self.mixed, running: "moonshine", language: "de"))
        XCTAssertEqual(models.savedProblem, "Moonshine doesn’t understand German. Choose another model.")
        XCTAssertTrue(models.offering("de").models.contains { $0.id == "moonshine" }, "it's still the one in use")

        let automatic = SpeechModels(Self.speaking(Self.mixed, running: "moonshine", language: "auto"))
        XCTAssertNil(automatic.savedProblem, "it hears English")

        var known = Self.speaking(Self.mixed, running: "moonshine", language: "xx")
        known.sttChoices.removeAll { !$0.hasLanguages }
        XCTAssertEqual(
            SpeechModels(known).savedProblem?.hasSuffix("Choose another language."), true)
    }

    func testALanguageTakesTheCurrentModelThenOneOnThisMacThenADownload() {
        var inspection = Self.speaking(Self.mixed, running: "moonshine", language: "en")
        func chosen(_ language: String) -> String? { SpeechModels(inspection).bestModel(for: language)?.id }

        XCTAssertEqual(chosen("en-GB"), "moonshine")
        XCTAssertEqual(chosen("auto"), "parakeet")
        inspection.models[0].files = .absent
        XCTAssertEqual(chosen("auto"), "whisper-candle")
        XCTAssertEqual(chosen("de"), "parakeet", "nobody knows what nemotron understands")
        XCTAssertNil(chosen("xx"))
    }

    static func persianModels(whisper: Aria_Setup_V1_ModelFiles = .complete) -> Aria_Setup_V1_Inspection {
        var inspection = Self.speaking(
            ["parakeet": (["en"], true), "whisper-candle": (["en", "fa"], true)],
            running: "parakeet", language: "auto")
        var tinyasr = Self.engine("tinyasr")
        tinyasr.label = "TinyASR"
        tinyasr.languages.codes = ["fa"]
        tinyasr.languages.preferred = ["fa"]
        inspection.sttChoices.append(tinyasr)
        inspection.models = [
            model("parakeet", files: .complete), model("whisper-candle", files: whisper),
            model("nemotron", files: .external), model("tinyasr", files: .absent),
        ]
        return inspection
    }

    func testALanguageSwitchesToTheModelThatHearsItBestOnceItsOnThisMac() {
        var inspection = Self.persianModels()
        func chosen(_ language: String) -> String? { SpeechModels(inspection).bestModel(for: language)?.id }

        XCTAssertEqual(chosen("fa"), "whisper-candle", "another installed model understands Persian")
        inspection.defaults.sttEngineID = "whisper-candle"
        XCTAssertEqual(chosen("fa"), "whisper-candle", "the best one isn't here")
        inspection.models[inspection.models.count - 1].files = .complete
        XCTAssertEqual(chosen("fa-IR"), "tinyasr")
        XCTAssertEqual(chosen("auto"), "whisper-candle")

        inspection.defaults.sttEngineID = "nemotron"
        XCTAssertEqual(chosen("fa"), "nemotron", "a model of the person's own stays")
        inspection.defaults.sttEngineID = "parakeet"
        inspection.sttRunsOn = .server
        XCTAssertEqual(chosen("fa"), "parakeet")
    }

    func testAModelWithUnknownLanguagesNeverHidesOrWarns() {
        let custom = SpeechModels(Self.speaking(Self.mixed, running: "nemotron", language: "ja"))
        XCTAssertNil(custom.savedProblem)
        XCTAssertEqual(custom.bestModel(for: "de")?.id, "nemotron")

        var server = Self.speaking(Self.mixed, running: "moonshine", language: "de")
        server.sttRunsOn = .server
        for inspection in [server, Self.mac(running: "moonshine")] {
            let models = SpeechModels(inspection)
            XCTAssertEqual(models.bestModel(for: "de")?.id, "moonshine")
            XCTAssertEqual(models.languageChoices(including: "en"), ["auto", "en"])
            XCTAssertEqual(models.offering("de"), models)
        }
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
