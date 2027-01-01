import XCTest

@testable import Aria

@MainActor
final class SettingControlTests: XCTestCase {
    private let settings = Aria_Daemon_V1_Settings.with {
        $0.outputMode = .insert
        $0.deliveryMode = .streaming
        $0.historyEnabled = true
        $0.sttLanguage = "en"
        $0.ttsRate = 1
        $0.ariaKey = .rightOption
    }

    func testAChangeHereSetsTheOppositeOfWhatTheSwitchShows() throws {
        var values = SettingValues(daemon: settings)
        XCTAssertEqual(
            SettingsRow.muteWhileRecording.control(in: values)?.kind,
            .toggle(isOn: false, edit: .daemon(\.muteSound, true)))

        values.daemon?.muteSound = true
        XCTAssertEqual(
            SettingsRow.muteWhileRecording.control(in: values)?.kind,
            .toggle(isOn: true, edit: .daemon(\.muteSound, false)))
    }

    func testASettingThatNeedsAnotherSaysWhichToTurnOn() {
        var values = SettingValues(daemon: settings)
        values.daemon?.historyEnabled = false
        values.isPhonePairingOn = false
        XCTAssertEqual(SettingsRow.keepAudio.control(in: values)?.offReason, "Turn on “Save history” first.")
        XCTAssertEqual(SettingsRow.afterCall.control(in: values)?.offReason, "Turn on “Save history” first.")
        XCTAssertEqual(SettingsRow.phoneReturn.control(in: values)?.offReason, "Turn on “Phone pairing” first.")
        XCTAssertEqual(
            SettingsRow.installUpdates.control(in: values)?.offReason,
            "Turn on “Automatically check for updates” first.")

        values.daemon?.historyEnabled = true
        values.isPhonePairingOn = true
        values.local = [.checkForUpdates]
        for row in [SettingsRow.keepAudio, .afterCall, .phoneReturn, .installUpdates] {
            XCTAssertEqual(row.control(in: values)?.isEnabled, true, "\(row)")
        }
    }

    func testOnlyTypeMyVoiceNeedsAnOwnerToTurnOnButAlwaysTurnsOff() {
        var values = SettingValues(daemon: settings)
        XCTAssertEqual(SettingsRow.onlyTypeMyVoice.control(in: values)?.isEnabled, false)
        values.ownVoiceSummary = "Make one voice the owner to use this."
        XCTAssertEqual(
            SettingsRow.onlyTypeMyVoice.control(in: values)?.explanation, "Make one voice the owner to use this.")
        values.daemon?.ownVoiceOnly = true
        XCTAssertEqual(SettingsRow.onlyTypeMyVoice.control(in: values)?.isEnabled, true)
    }

    func testDeliverShowsAfterRecordingAndWhyWhileStreamingIsUnavailable() {
        var values = SettingValues(daemon: settings)
        XCTAssertEqual(SettingsRow.deliver.control(in: values)?.value, "While speaking")

        values.streamingUnavailable = [
            .with {
                $0.outputMode = .insert
                $0.reason = .model
            }
        ]
        var inspection = Aria_Setup_V1_Inspection()
        inspection.defaults.sttEngineID = "whisper"
        inspection.sttChoices = [
            .with {
                $0.id = "whisper"
                $0.label = "Whisper"
            }
        ]
        values.speechModels = SpeechModels(inspection)
        let control = SettingsRow.deliver.control(in: values)
        XCTAssertEqual(control?.value, "After recording stops")
        XCTAssertEqual(control?.offReason, "Whisper can’t type while you speak.")
    }

    func testTheLanguageListLeavesOutWhatTheSpeechModelDoesntUnderstand() {
        var inspection = Aria_Setup_V1_Inspection()
        inspection.defaults.sttEngineID = "moonshine"
        inspection.sttChoices = [("moonshine", ["en"], false), ("parakeet", ["de", "en"], true)].map {
            id, codes, detects in
            .with {
                $0.id = id
                $0.settable = true
                $0.languages.codes = codes
                $0.languages.detects = detects
            }
        }
        var values = SettingValues(daemon: settings)
        func offered() -> Set<String> {
            guard case .options(let options) = SettingsRow.language.control(in: values)?.kind else { return [] }
            return Set(options.map(\.id))
        }

        values.speechModels = SpeechModels(inspection)
        XCTAssertEqual(offered(), ["en"])
        values.daemon?.sttLanguage = "auto"
        XCTAssertEqual(offered(), ["auto", "en"], "the saved one always shows")
        inspection.defaults.sttEngineID = "parakeet"
        values.speechModels = SpeechModels(inspection)
        XCTAssertEqual(offered(), ["auto", "de", "en"])

        values.changingSpeechModel = "moonshine"
        XCTAssertEqual(SettingsRow.language.control(in: values)?.isEnabled, false)
    }

    func testTheSpeechModelNamesTheServerWhileItRecognizesSpeech() {
        var values = SettingValues(daemon: settings)
        XCTAssertEqual(SettingsRow.speechModel.control(in: values)?.isEnabled, true)
        values.runsOn = .server
        XCTAssertEqual(SettingsRow.speechModel.control(in: values)?.value, "Your server")
        XCTAssertEqual(SettingsRow.speechModel.control(in: values)?.isEnabled, false)
        XCTAssertEqual(SettingsRow.serverRecognition.control(in: values)?.value, "On")
    }

    func testTheAssistantSaysWhyItHasNoNameYet() {
        var values = SettingValues()
        XCTAssertEqual(SettingsRow.assistant.control(in: values)?.value, "Connecting…")
        values.hasDaemonFailed = true
        XCTAssertEqual(SettingsRow.assistant.control(in: values)?.value, "Unavailable")
        values.daemon = settings
        XCTAssertEqual(SettingsRow.assistant.control(in: values)?.value, "Choose…")
        values.assistantName = "Codex"
        XCTAssertEqual(SettingsRow.assistant.control(in: values)?.value, "Codex")
    }

    func testAfterACallOffersTheNoteThenPromptsThatAreOnThenNothing() throws {
        var off = Aria_Daemon_V1_Prompt.stub(file: "/Polish.md", id: "polish")
        off.enabled = false
        var values = SettingValues(daemon: settings)
        values.daemon?.prompts.entries = [.stub(file: "/Summarize.md", id: "note"), off]
        let control = try XCTUnwrap(SettingsRow.afterCall.control(in: values))
        guard case .options(let options) = control.kind else { return XCTFail("\(control.kind)") }

        XCTAssertEqual(options.map(\.title), ["Note", "Summarize", "Nothing"])
        XCTAssertEqual(
            options.map(\.edit),
            ["note", "prompt:note", "none"].map { .daemon(\.transcriptionAfterCall, $0) })
        XCTAssertEqual(control.value, "Note")

        for (choice, title) in [
            ("note", "Note"), ("prompt:note", "Summarize"), ("prompt:polish", "Nothing"),
            ("prompt:removed", "Nothing"), ("none", "Nothing"),
        ] {
            values.daemon?.transcriptionAfterCall = choice
            XCTAssertEqual(SettingsRow.afterCall.control(in: values)?.value, title)
        }
    }

    func testAfterACallSaysWhoGetsItsTextUnlessNothingRuns() {
        var values = SettingValues(daemon: settings)
        XCTAssertEqual(SettingsRow.afterCall.control(in: values)?.note, "Your assistant gets the call’s text.")
        values.assistantInUse = .claudeCode
        XCTAssertEqual(
            SettingsRow.afterCall.control(in: values)?.note,
            "Your assistant gets the call’s text. Now: Claude Code.", "nobody chose one, so it goes to Aria's default")
        values.assistantName = "Codex"
        XCTAssertEqual(
            SettingsRow.afterCall.control(in: values)?.note, "Your assistant gets the call’s text. Now: Codex.")
        values.daemon?.assistantID = .localModel
        XCTAssertEqual(
            SettingsRow.afterCall.control(in: values)?.note,
            "The call’s text goes only to the model server on your Mac.")
        for prompt in ["none", "prompt:removed"] {
            values.daemon?.transcriptionAfterCall = prompt
            XCTAssertNil(SettingsRow.afterCall.control(in: values)?.explanation)
        }
    }

    func testAnUnknownAriaKeyStaysUntouched() {
        var values = SettingValues(daemon: settings)
        values.daemon?.ariaKey = .unspecified
        XCTAssertEqual(SettingsRow.ariaKey.control(in: values)?.isEnabled, false)
    }

    func testOnlyTurningMemoryOnNeedsConsent() {
        XCTAssertEqual(SettingEdit.daemon(\.memoryEnabled, true).consent(changing: settings), .memory)
        XCTAssertNil(SettingEdit.daemon(\.memoryEnabled, false).consent(changing: settings))
        XCTAssertNil(SettingEdit.daemon(\.historyEnabled, true).consent(changing: settings))
    }

    func testTheSpeakingRateTakesATypedNumberInRange() throws {
        let control = try XCTUnwrap(SettingsRow.speakingRate.control(in: SettingValues(daemon: settings)))
        guard case .entry(let entry) = control.kind else { return XCTFail("\(control.kind)") }

        XCTAssertEqual(entry.option(typing: " 1.52 ")?.edit, .daemon(\.ttsRate, 1.5))
        for text in ["", "fast", "0.1", "5", "nan"] { XCTAssertNil(entry.option(typing: text), text) }
    }

    /// The app leaves out a key it has no words for, so a new or renamed one has to be placed here.
    func testEveryKeyHasARowAPageOrWordsOfItsOwn() throws {
        let table = URL(filePath: #filePath).deletingLastPathComponent()
            .appending(path: "../../../crates/aria-settings/src/keys.rs").standardizedFileURL
        let declarations = try String(contentsOf: table, encoding: .utf8)
        let offered = declarations.matches(of: /: "([a-z_.]+)", (?:Live|Restart), (?:Mac|Phone), Everyone,/)
            .map { String($0.1) }
        let shownOnAPage = [
            "assistant.id", "assistant.models", "provider.endpoint", "tts.rate", "stt.backend", "stt.model",
            "dictation.delivery_mode", "dictation.output_mode", "dictation.cleanup.enabled", "dictation.microphone",
            "dictation.mute_sound", "dictation.hold_microphone", "dictation.return_sends", "dictation.auto_stop_ms",
            "stt.language", "dictation.own_voice_only", "dictation.vocabulary.enabled", "dictation.vocabulary.dir",
            "stt.runs_on", "shortcuts.aria_key", "shortcuts.prompt_list", "shortcuts.ask", "history.enabled",
            "history.keep_audio", "stats.enabled", "transcription.call_alerts", "transcription.after_call",
            "memory.enabled", SettingsKey.phoneEnabled, "phone.submits", "prompts", "application_overrides",
        ]
        XCTAssertEqual(offered.sorted(), (FileSetting.allCases.map(\.rawValue) + shownOnAPage).sorted())
    }

    func testWhatASettingSaysIsAtMostTwoSentences() {
        for setting in FileSetting.allCases {
            let said = [setting.help, setting.accepts].compactMap(\.self).joined(separator: " ")
            XCTAssertLessThanOrEqual(said.matches(of: /[.!?](?= |$)/).count, 2, "\(setting): \(said)")
        }
    }

    func testTheListHoldsEachSettingOnce() {
        let settings = Setting.all(
            values: SettingValues(daemon: settings),
            keys: [.stub("tts.rate", .number), .stub("wake.enabled", .toggle)])

        XCTAssertEqual(settings.count, Set(settings.map(\.id)).count)
        XCTAssertEqual(settings.filter { $0.section == .file }.map(\.title), ["Wake word"])
        XCTAssertEqual(settings.last?.id, .file(.wakeWord))
        XCTAssertTrue(settings.contains { $0.id == .pane(.prompts) }, "a page without rows is found too")
        XCTAssertFalse(settings.contains { $0.id == .row(.transcriptsFolder) }, "an old daemon sends no folder")
    }
}
