import XCTest

@testable import Aria

final class LanguageChoiceTests: XCTestCase {
    private static func models(running current: String, language: String, hasParakeet: Bool = true) -> SpeechModels {
        var inspection = SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: current, language: language)
        if !hasParakeet { inspection.models[0].files = .absent }
        return SpeechModels(inspection)
    }

    private let english = models(running: "moonshine", language: "en")
    private let withoutParakeet = models(running: "moonshine", language: "en", hasParakeet: false)

    func testAModelOnThisMacTakesOverAndSaysSo() throws {
        let german = Self.models(running: "parakeet", language: "de")
        var choice = LanguageChoice()

        let step = choice.choose("de", saved: "en", in: english)
        XCTAssertEqual(step, .change(to: try XCTUnwrap(english.model("parakeet"))))
        XCTAssertEqual(choice.waiting, "de")
        XCTAssertNil(choice.offer(in: english))
        XCTAssertNil(choice.note(in: english), "nothing switched yet")

        choice.follow(german, from: english, isChanging: true)
        choice.changeEnded(failed: false, in: german)
        XCTAssertEqual(choice.waiting, "de", "the daemon still reads the old language")
        choice.waiting = nil
        XCTAssertEqual(choice.note(in: german), "Switched to Parakeet for German.")

        XCTAssertEqual(choice.choose("en", saved: "de", in: german), .save, "the model stays")
        XCTAssertNil(choice.note(in: german))
    }

    func testTheNoteSurvivesADaemonThatReadsThePairFirst() {
        let detecting = Self.models(running: "parakeet", language: "auto")
        var choice = LanguageChoice()
        _ = choice.choose("auto", saved: "en", in: english)

        choice.waiting = nil
        choice.follow(detecting, from: english, isChanging: true)
        choice.changeEnded(failed: false, in: detecting)

        XCTAssertEqual(choice.note(in: detecting), "Switched to Parakeet, which detects the language you speak.")
    }

    func testAModelToDownloadWaitsForThePerson() throws {
        let parakeet = try XCTUnwrap(withoutParakeet.model("parakeet"))
        var choice = LanguageChoice()

        XCTAssertEqual(choice.choose("de", saved: "en", in: withoutParakeet), .offer(parakeet))
        XCTAssertEqual(choice.note(in: withoutParakeet), "Moonshine doesn’t understand German. Parakeet does.")

        choice.changeEnded(failed: true, in: withoutParakeet)
        XCTAssertEqual(choice.offer(in: withoutParakeet), parakeet, "the download can be tried again")

        XCTAssertNil(choice.choose("en", saved: "en", in: withoutParakeet), "nothing was saved, so nothing is now")
        XCTAssertEqual(choice, LanguageChoice())
    }

    func testAPaletteRequestWaitsForInspectionAndOffersTheDownloadOnlyOnce() {
        var request: String? = "de"
        var choice = LanguageChoice()
        XCTAssertNil(choice.consume(&request, saved: "en", in: SpeechModels()))
        XCTAssertNil(choice.waiting)

        XCTAssertEqual(
            choice.consume(&request, saved: "en", in: withoutParakeet),
            "Moonshine doesn’t understand German. Parakeet does.")
        XCTAssertEqual(choice.waiting, "de")
        XCTAssertEqual(choice.offer(in: withoutParakeet)?.id, "parakeet")
        XCTAssertNil(request)

        _ = choice.choose("fr", saved: "en", in: withoutParakeet)
        XCTAssertNil(choice.consume(&request, saved: "en", in: withoutParakeet))
        XCTAssertEqual(choice.waiting, "fr")
    }

    func testAStalePaletteRequestDoesNotLeaveAnUnsavedLanguageSelected() {
        for (language, models) in [("de", english), ("ja", english), ("de-AT", withoutParakeet), ("xx", english)] {
            var choice = LanguageChoice(waiting: "fr")
            var request: String? = language
            XCTAssertNil(choice.consume(&request, saved: "en", in: models))
            XCTAssertNil(request)
            XCTAssertNil(choice.waiting)
        }
    }

    func testAPaletteOfferSurvivesEitherReaderCatchingUpToFrench() {
        func models(_ language: String) -> SpeechModels {
            var inspection = SpeechModelsTests.speaking(
                SpeechModelsTests.mixed, running: "parakeet", language: language)
            inspection.models[2].files = .absent
            return SpeechModels(inspection)
        }
        let french = models("fr")
        let english = models("en")
        for daemonFirst in [true, false] {
            var choice = LanguageChoice()
            var request: String? = "ja"
            _ = choice.consume(&request, saved: daemonFirst ? "fr" : "en", in: daemonFirst ? english : french)
            if daemonFirst {
                choice.follow(french, from: english, isChanging: false)
            } else {
                choice.savedChanged(to: "fr", in: french)
            }
            XCTAssertEqual(choice.waiting, "ja")
            XCTAssertEqual(choice.offer(in: french)?.id, "whisper-candle")
            choice.follow(models("de"), from: french, isChanging: false)
            XCTAssertNil(choice.waiting, "a new edit still cancels the offer")
        }
    }

    func testInstallingTheOfferedModelElsewhereRestoresTheSavedLanguage() {
        var choice = LanguageChoice(waiting: "de")
        choice.follow(english, from: withoutParakeet, isChanging: false)
        XCTAssertNil(choice.waiting)
    }

    func testFinishingADownloadKeepsTheLanguageUntilTheSwitchLands() {
        var choice = LanguageChoice(waiting: "de")
        choice.follow(english, from: withoutParakeet, isChanging: true)
        XCTAssertEqual(choice.waiting, "de")
    }

    func testPersianOffersThePreferredDownloadEvenWhenTheMissingCurrentModelUnderstandsIt() throws {
        var inspection = SpeechModelsTests.persianModels(whisper: .absent)
        inspection.defaults.sttEngineID = "whisper-candle"
        let models = SpeechModels(inspection)
        let tinyasr = try XCTUnwrap(models.model("tinyasr"))
        var choice = LanguageChoice()

        XCTAssertEqual(choice.choose("fa", saved: "auto", in: models), .offer(tinyasr))
        XCTAssertEqual(choice.offer(in: models), tinyasr)
        XCTAssertEqual(choice.note(in: models), "Download TinyASR for Persian.")
    }

    func testAChangeThatSavesNothingBringsTheOldLanguageBack() {
        for (models, failed) in [(english, true), (withoutParakeet, false)] {
            var choice = LanguageChoice()
            _ = choice.choose("de", saved: "en", in: models)
            choice.changeEnded(failed: failed, in: models)
            XCTAssertEqual(choice, LanguageChoice())
        }
    }

    func testAnotherClientsChangeEndsTheWait() {
        var choice = LanguageChoice()
        _ = choice.choose("de", saved: "en", in: withoutParakeet)
        choice.follow(
            Self.models(running: "whisper-candle", language: "ja"), from: withoutParakeet, isChanging: false)
        XCTAssertEqual(choice, LanguageChoice())
    }
}
