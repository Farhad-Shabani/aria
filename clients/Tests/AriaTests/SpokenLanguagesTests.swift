import XCTest

@testable import Aria

final class SpokenLanguagesTests: XCTestCase {
    private let languages = Aria_Setup_V1_SpeechLanguages.with {
        $0.codes = ["de", "en", "fil", "fr", "jv", "nb", "pt"]
        $0.detects = true
    }

    /// Setup checks these codes in Rust too, and both must agree.
    func testARegionAndAReplacedCodeNameTheirLanguage() {
        for code in ["en-US", "pt-BR", "no", "nb", "tl", "fil", "jw", "jv", "auto"] {
            XCTAssertTrue(languages.understands(code), code)
        }
        for code in ["auto-US", "xx"] {
            XCTAssertFalse(languages.understands(code), code)
        }
    }

    func testTheMacsOwnLanguagesComeFirstOnceEach() {
        let choices = SpokenLanguages.choices(
            of: [languages], including: "en", preferred: ["fr-CA", "fa-CA", "en-CA", "fr-FR"])

        XCTAssertEqual(choices.prefix(3), ["auto", "fr", "en"])
        XCTAssertEqual(choices.dropFirst(3).sorted(), ["de", "fil", "jv", "nb", "pt"])
    }
}
