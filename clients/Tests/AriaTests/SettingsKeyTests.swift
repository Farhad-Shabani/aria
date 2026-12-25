import XCTest

@testable import Aria

final class SettingsKeyTests: XCTestCase {
    private static let shown = """
        [
          {"key": "wake.enabled", "value": false, "state": "default", "description": "Starts dictation.", "restart_required": false},
          {"key": "wake.threshold", "value": 0.6, "state": "set", "description": "Detection score.", "restart_required": false},
          {"key": "phone.port", "value": 9850, "state": "default", "description": "The port.", "restart_required": false},
          {"key": "tts.fallback", "value": null, "state": "default", "description": "The fallback.", "restart_required": false},
          {"key": "wake.backend", "value": "livekit", "state": "set", "description": "The backend.", "restart_required": false},
          {"key": "assistant.project_roots", "value": ["~/a", "~/b"], "state": "set", "description": "Folders.", "restart_required": false},
          {"key": "prompts", "value": {"x": {}}, "state": "set", "description": "Prompts.", "restart_required": false},
          {"key": "gone.key", "value": 1, "state": "set", "description": "Not in the schema.", "restart_required": false}
        ]
        """
    private static let schema = """
        {"type": "object", "properties": {
          "wake": {"type": "object", "properties": {
            "enabled": {"type": "boolean", "default": false},
            "threshold": {"type": "number", "default": 0.5},
            "backend": {"type": "string", "enum": ["openwakeword", "livekit"], "default": "openwakeword"}}},
          "phone": {"type": "object", "properties": {"port": {"type": "integer", "default": 9850}}},
          "tts": {"type": "object", "properties": {"fallback": {"type": "string", "enum": ["none", "system"]}}},
          "assistant": {"type": "object", "properties": {
            "project_roots": {"type": "array", "items": {"type": "string"}, "default": []}}},
          "prompts": {"type": "object", "additionalProperties": {"type": "object"}}}}
        """

    private func keys() throws -> [String: SettingsKey] {
        let all = try SettingsKey.all(shown: Data(Self.shown.utf8), schema: Data(Self.schema.utf8))
        return Dictionary(uniqueKeysWithValues: all.map { ($0.path, $0) })
    }

    func testKeysTakeTheirValueFromTheFileAndTheirShapeFromTheSchema() throws {
        let keys = try keys()

        XCTAssertEqual(keys["wake.enabled"]?.kind, .toggle)
        XCTAssertEqual(keys["phone.port"]?.kind, .integer)
        XCTAssertEqual(keys["wake.backend"]?.kind, .choice(["openwakeword", "livekit"]))
        XCTAssertNil(keys["prompts"], "a table has its own page")
        XCTAssertNil(keys["gone.key"])
        XCTAssertEqual(
            keys.mapValues(\.control.value),
            [
                "wake.enabled": "Off", "wake.threshold": "0.6", "phone.port": "Default (9850)",
                "tts.fallback": "Default", "wake.backend": "livekit", "assistant.project_roots": "~/a, ~/b",
            ])
    }

    func testASwitchFlips() throws {
        XCTAssertEqual(
            try keys()["wake.enabled"]?.control.kind,
            .toggle(isOn: false, edit: .file(key: "wake.enabled", .bool(true))))
    }

    func testAChoiceMarksOneOptionAndOffersTheDefault() throws {
        guard case .options(let options) = try keys()["wake.backend"]?.control.kind else { return XCTFail() }
        XCTAssertEqual(options.map(\.title), ["Default (openwakeword)", "openwakeword", "livekit"])
        XCTAssertEqual(options.filter(\.isChosen).map(\.id), ["livekit"])
        XCTAssertEqual(options.first?.edit, .file(key: "wake.backend", nil))
    }

    func testTypedTextStaysTextAndANumberMustBeOne() {
        let text = SettingEntry(target: .text(key: "stt.device"), value: "", options: [])
        XCTAssertEqual(text.option(typing: "123")?.edit, .file(key: "stt.device", .text("123")))
        XCTAssertEqual(
            text.option(typing: "~/a \"b\"/c")?.edit, .file(key: "stt.device", .text("~/a \"b\"/c")))

        let port = SettingEntry(target: .integer(key: "phone.port"), value: "", options: [])
        XCTAssertEqual(port.option(typing: "9851")?.edit, .file(key: "phone.port", .number(9851)))
        XCTAssertNil(port.option(typing: "1.5"))
    }

    func testValuesAreWrittenAsTheCLIReadsThem() {
        let literals: [(SettingsKeyValue, String)] = [
            (.bool(true), "on"), (.bool(false), "off"), (.number(9851), "9851"), (.number(0.7), "0.7"),
            (.text("123"), "\"123\""), (.text("~/a \"b\"/c"), #""~/a \"b\"/c""#),
        ]
        for (value, literal) in literals { XCTAssertEqual(value.literal, literal) }
    }

    func testASwitchThatAwaitsARestartStillRunsAsItStarted() {
        var key = SettingsKey.stub("phone.enabled", .toggle, value: .bool(true), isSet: true)
        XCTAssertTrue(key.isOnNow)
        key.awaitsRestart = true
        XCTAssertFalse(key.isOnNow)
    }

    func testARefusalKeepsTheReasonWithoutItsPlaceInADraft() {
        XCTAssertEqual(
            SettingsRefusal(stderr: Data("refused: line 6, column 1: wake.threshold must be finite; got 2\n".utf8))?
                .message, "wake.threshold must be finite; got 2")
        XCTAssertEqual(
            SettingsRefusal(stderr: Data("refused: there is no setting named nope\n".utf8))?.message,
            "there is no setting named nope")
        XCTAssertNil(SettingsRefusal(stderr: Data("Error: cannot read".utf8)))
    }
}
