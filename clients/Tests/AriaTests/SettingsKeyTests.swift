import XCTest

@testable import Aria

final class SettingsKeyTests: XCTestCase {
    private static let shown = """
        [
          {"key": "wake.enabled", "value": false, "state": "default", "description": "Starts dictation.", "restart_required": false, "offered": true},
          {"key": "wake.threshold", "value": 0.6, "state": "set", "description": "Detection score.", "restart_required": false, "offered": true},
          {"key": "phone.port", "value": 9850, "state": "default", "description": "The port.", "restart_required": false, "offered": true},
          {"key": "tts.fallback", "value": null, "state": "default", "description": "The fallback.", "restart_required": false, "offered": true},
          {"key": "wake.backend", "value": "livekit", "state": "set", "description": "The backend.", "restart_required": false, "offered": true},
          {"key": "assistant.project_roots", "value": ["~/a", "~/b"], "state": "set", "description": "Folders.", "restart_required": false, "offered": true},
          {"key": "prompts", "value": {"x": {}}, "state": "set", "description": "Prompts.", "restart_required": false, "offered": true},
          {"key": "gone.key", "value": 1, "state": "set", "description": "Not in the schema.", "restart_required": false, "offered": true},
          {"key": "capture.pace", "value": null, "state": "default", "description": "Testing only.", "restart_required": false, "offered": false}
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
          "capture": {"type": "object", "properties": {"pace": {"type": "string"}}},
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
        XCTAssertNil(keys["capture.pace"], "it does nothing on this Mac")
        XCTAssertEqual(
            keys.mapValues { key in FileSetting(rawValue: key.path).flatMap { key.control(of: $0).value } },
            [
                "wake.enabled": "Off", "wake.threshold": "0.6", "phone.port": "Default (9850)",
                "tts.fallback": "Default", "wake.backend": "LiveKit", "assistant.project_roots": "~/a, ~/b",
            ])
    }

    func testASwitchFlips() throws {
        XCTAssertEqual(
            try keys()["wake.enabled"]?.control(of: .wakeWord).kind,
            .toggle(isOn: false, edit: .file(.wakeWord, .bool(true))))
    }

    func testAChoiceMarksOneOptionAndOffersTheDefault() throws {
        guard case .options(let options) = try keys()["wake.backend"]?.control(of: .wakeWordEngine).kind else {
            return XCTFail()
        }
        XCTAssertEqual(options.map(\.title), ["Default (openWakeWord)", "openWakeWord", "LiveKit"])
        XCTAssertEqual(options.filter(\.isChosen).map(\.id), ["livekit"])
        XCTAssertEqual(options.first?.edit, .file(.wakeWordEngine, nil))
    }

    func testAudioRetentionShowsWhenTheRecordingIsDeleted() {
        let key = SettingsKey.stub(
            "transcription.audio_retention", .choice(["temporary", "24h", "linked"]),
            value: .text("24h"), defaultValue: .text("temporary"), isSet: true)
        guard case .options(let options) = key.control(of: .macAudioRetention).kind else { return XCTFail() }
        XCTAssertEqual(
            options.map(\.title),
            [
                "Default (Until the transcript is done)", "Until the transcript is done", "24 hours",
                "As long as the transcript",
            ])
        XCTAssertEqual(options.filter(\.isChosen).map(\.title), ["24 hours"])
        XCTAssertEqual(options.last?.edit, .file(.macAudioRetention, .text("linked")))
    }

    func testTypedTextStaysTextAndANumberMustBeOne() {
        let text = SettingEntry(target: .text(.wakeWordModel), value: "", options: [])
        XCTAssertEqual(text.option(typing: "123")?.edit, .file(.wakeWordModel, .text("123")))
        XCTAssertEqual(
            text.option(typing: "~/a \"b\"/c")?.edit, .file(.wakeWordModel, .text("~/a \"b\"/c")))

        let port = SettingEntry(target: .integer(.pairingPort), value: "", options: [])
        XCTAssertEqual(port.option(typing: "9851")?.edit, .file(.pairingPort, .number(9851)))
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

    func testARefusalIsWordedByItsReasonNeverByTheCLI() throws {
        func notice(_ error: String, to value: SettingsKeyValue? = .number(2)) throws -> String {
            let report = Data(#"{"applied":false,"error":{"message":"raw words","column":1,\#(error)}}"#.utf8)
            return try XCTUnwrap(SettingsRefusal(report: report))
                .notice(changing: .wakeWordStrictness, to: value)
        }
        XCTAssertEqual(
            try notice(#""reason":"value","depends_on":null,"line":6"#),
            "“2” doesn’t work for “Wake word strictness”. Use a number above 0, up to 1.")
        XCTAssertEqual(
            try notice(#""reason":"value","depends_on":"wake.model","line":6"#),
            "`wake.threshold` and `wake.model` go together. Change both in your settings file.")
        XCTAssertEqual(
            try notice(#""reason":"value","depends_on":null,"line":null"#, to: nil),
            "“Wake word strictness” needs a value. Use a number above 0, up to 1.")
        XCTAssertEqual(
            try notice(#""reason":"file_invalid","depends_on":null,"line":4"#),
            "Your settings file isn’t valid. Fix line 4, then try again.")
        XCTAssertEqual(
            try notice(#""reason":"file_read_only","depends_on":null,"line":null"#), SettingsAttention.readOnly.message)
        XCTAssertNil(SettingsRefusal(report: Data(#"{"applied":true,"error":null}"#.utf8)))
        XCTAssertNil(SettingsRefusal(report: Data()))
    }
}
