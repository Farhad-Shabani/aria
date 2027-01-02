import XCTest

@testable import Aria

@MainActor
final class PaletteSettingsTests: XCTestCase {
    private static let tab = PaletteTests.key("\t", [], code: 48)

    private var settings: DaemonSettings?

    private func openSettings(
        _ store: AllSettings, daemon: Aria_Daemon_V1_Settings? = nil,
        answers: [Aria_Daemon_V1_Settings] = [],
        openSettings: @escaping @MainActor (SettingsPaneRequest.Destination?) -> Void = { _ in }
    ) async throws -> (PaletteController, FakeSettingsTransport) {
        let transport = FakeSettingsTransport()
        if let daemon { transport.snapshots = [.with { $0.settings = daemon }] }
        transport.updates = answers.map { settings in .with { $0.snapshot.settings = settings } }
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        self.settings = settings
        store.track(settings)
        let controller = PaletteController.stub(allSettings: store, openSettings: openSettings)
        controller.track(settings)
        controller.model.query = "/settings"
        XCTAssertTrue(controller.press(Self.tab))
        XCTAssertEqual(controller.model.listing, .settings)
        try await waitForViews { controller.model.items.count > 10 }
        return (controller, transport)
    }

    private func select(_ query: String, in controller: PaletteController) -> PaletteCommand? {
        controller.model.query = query
        return controller.model.selected?.command
    }

    func testTabListsTheSettingsButNeverChangesOne() async throws {
        var changes: [LocalSetting] = []
        let store = AllSettings.stub(set: { setting, _ in changes.append(setting) })
        let controller = PaletteController.stub(allSettings: store)
        controller.model.query = "/settings"

        XCTAssertTrue(controller.press(Self.tab))
        XCTAssertEqual(controller.model.listing, .settings)
        XCTAssertEqual(select("captions", in: controller)?.title, "Show captions")
        _ = controller.press(Self.tab)
        XCTAssertEqual(changes, [])
        XCTAssertEqual(controller.model.query, "captions")
    }

    func testReturnFlipsASwitchInPlace() async throws {
        var on: Set<LocalSetting> = []
        let store = AllSettings.stub(
            isOn: { on.contains($0) }, set: { if $1 { on.insert($0) } else { on.remove($0) } })
        let (controller, _) = try await openSettings(store)
        XCTAssertEqual(select("captions", in: controller)?.value, "Off")
        XCTAssertEqual(controller.returnTitle, "Turn On")

        controller.chooseSelected()

        try await waitForViews { controller.model.selected?.command?.value == "On" }
        XCTAssertEqual(on, [.captions])
        XCTAssertEqual(controller.model.query, "captions", "the list stays as it was")
        XCTAssertEqual(controller.returnTitle, "Turn Off")
    }

    func testPickingAnOptionSavesItAndGoesBackToItsRow() async throws {
        let before = Aria_Daemon_V1_Settings.with { $0.sttLanguage = "en" }
        let after = Aria_Daemon_V1_Settings.with { $0.sttLanguage = "auto" }
        let setup = SetupStatus()
        setup.show(SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "parakeet", language: "en"))
        let (controller, transport) = try await openSettings(.stub(setup: setup), daemon: before, answers: [after])
        XCTAssertEqual(select("language", in: controller)?.value, "English")
        XCTAssertTrue(controller.press(Self.tab))
        XCTAssertEqual(controller.model.setting?.title, "Language")
        XCTAssertEqual(controller.model.selected?.command?.title, "English", "the current value is selected")

        XCTAssertEqual(select("auto", in: controller)?.title, "Automatic")
        XCTAssertNil(controller.model.selected?.command?.detail)
        controller.chooseSelected()

        XCTAssertEqual(controller.model.listing, .settings)
        XCTAssertEqual(controller.model.query, "language")
        try await waitForViews { controller.model.selected?.command?.value == "Automatic" }
        XCTAssertEqual(transport.sentUpdates.map(\.patch.sttLanguage), ["auto"])
    }

    func testLanguageSwitchesToAnInstalledModelInOneChange() async throws {
        let setup = SetupStatus {
            SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "parakeet", language: "de")
        }
        setup.show(SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "moonshine", language: "en"))
        var requested: Aria_Setup_V1_SetSttEngineRequest?
        let change = SttEngineChange(
            effects: .init(run: { request, installedOnly, _ in
                XCTAssertTrue(installedOnly)
                await MainActor.run { requested = request }
                return .init()
            }), runner: SetupRunner())
        let (controller, transport) = try await openSettings(
            .stub(setup: setup, engineChange: change), daemon: .with { $0.sttLanguage = "en" })
        _ = select("language", in: controller)
        controller.chooseSelected()
        XCTAssertEqual(select("German", in: controller)?.detail, "Parakeet")
        controller.chooseSelected()

        try await waitForViews { !change.isRunning && setup.speechModels.current == "parakeet" }
        XCTAssertEqual(requested?.engineID, "parakeet")
        XCTAssertEqual(requested?.sttLanguage, "de")
        XCTAssertTrue(transport.sentUpdates.isEmpty)
        XCTAssertEqual(controller.model.listing, .settings)

        try await waitForViews {
            controller.model.selected?.command?.action == .listOptions(.row(.language))
        }
        XCTAssertEqual(controller.model.selected?.command?.value, "German")
        XCTAssertEqual(settings?.confirmed?.sttLanguage, "en")
        controller.chooseSelected()
        XCTAssertEqual(select("English", in: controller)?.isChosen, false)
        transport.updates = [.with { $0.snapshot.settings.sttLanguage = "en" }]
        controller.chooseSelected()
        try await waitForViews { controller.model.selected?.command?.value == "English" }
        XCTAssertEqual(transport.sentUpdates.map(\.patch.sttLanguage), ["en"])
    }

    func testLanguageNeedingADownloadOpensRecognitionInsteadOfApplyingAnEdit() async throws {
        var inspection = SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "moonshine", language: "en")
        inspection.models[0].files = .absent
        let setup = SetupStatus()
        setup.show(inspection)
        let (controller, transport) = try await openSettings(
            .stub(setup: setup), daemon: .with { $0.sttLanguage = "en" })
        _ = select("language", in: controller)
        controller.chooseSelected()
        let german = try XCTUnwrap(select("German", in: controller))
        XCTAssertEqual(german.detail, "Parakeet · \(ModelSize.text(250_000_000))")
        XCTAssertEqual(german.action, .openSettings(.language("de")))
        XCTAssertEqual(controller.returnTitle, "Review Download")
        controller.escape()
        XCTAssertTrue(transport.sentUpdates.isEmpty)
    }

    func testEscapeStepsBackThroughTheListsWithoutAChange() async throws {
        let (controller, transport) = try await openSettings(.stub(), daemon: .with { $0.sttLanguage = "en" })
        _ = select("language", in: controller)
        controller.chooseSelected()

        controller.escape()
        XCTAssertEqual(controller.model.listing, .settings)
        XCTAssertEqual(controller.model.selected?.command?.title, "Language")
        controller.escape()
        controller.escape()
        XCTAssertNil(controller.model.listing)
        XCTAssertEqual(controller.model.query, "/settings")
        XCTAssertEqual(controller.model.selected?.command, .settings)
        XCTAssertTrue(transport.sentUpdates.isEmpty)
    }

    func testMemoryAsksBeforeItTurnsOn() async throws {
        let on = Aria_Daemon_V1_Settings.with { $0.memoryEnabled = true }
        let store = AllSettings.stub()
        let (controller, transport) = try await openSettings(store, daemon: .init(), answers: [on])
        XCTAssertEqual(select("memory", in: controller)?.title, "Memory")

        controller.chooseSelected()

        let asked = try XCTUnwrap(controller.model.askedSetting)
        XCTAssertTrue(transport.sentUpdates.isEmpty)
        XCTAssertNil(store.apply(asked.edit, hasConsent: true))
        try await waitForViews { transport.sentUpdates.count == 1 }
        XCTAssertTrue(transport.sentUpdates[0].patch.memoryEnabled)
    }

    func testATypedValueIsSavedAndARefusalSaysWhy() async throws {
        var written: [String?] = []
        var threshold = SettingsKeyValue.number(0.5)
        let store = AllSettings.stub(
            keys: { [.stub("wake.threshold", .number, value: threshold, defaultValue: .number(0.5), isSet: true)] },
            setKey: { _, literal in
                written.append(literal)
                guard literal == "0.7" else {
                    throw SettingsRefusal(reason: .value)
                }
                threshold = .number(0.7)
            })
        let (controller, _) = try await openSettings(store)
        try await waitForViews { controller.model.items.last?.command?.title == "Wake word strictness" }
        for (typed, value) in [("0.7", "0.7"), ("2", "0.7")] {
            XCTAssertEqual(select("wake threshold", in: controller)?.title, "Wake word strictness")
            controller.chooseSelected()
            XCTAssertEqual(select(typed, in: controller)?.title, "Set to “\(typed)”")
            controller.chooseSelected()
            await eventually { !store.isSaving }
            try await waitForViews { controller.model.selected?.command?.value == value }
        }
        XCTAssertEqual(written, ["0.7", "2"])
        XCTAssertEqual(
            controller.settingFailure, "“2” doesn’t work for “Wake word strictness”. Use a number above 0, up to 1.")
        await store.refresh()
        XCTAssertNil(controller.settingFailure, "opening the settings again starts clean")
    }

    func testReturnOnTheCurrentValueChangesNothing() async throws {
        var writes = 0
        let store = AllSettings.stub(
            keys: { [.stub("wake.threshold", .number, value: .number(0.6), defaultValue: .number(0.5), isSet: true)] },
            setKey: { _, _ in writes += 1 })
        let (controller, _) = try await openSettings(store)
        try await waitForViews { controller.model.items.last?.command?.title == "Wake word strictness" }
        _ = select("threshold", in: controller)
        controller.chooseSelected()
        XCTAssertEqual(controller.model.selected?.command?.title, "0.6")
        XCTAssertNil(select("high", in: controller))
        XCTAssertEqual(controller.model.optionsHint, "Type a number")
        controller.model.query = ""

        controller.chooseSelected()

        XCTAssertEqual(controller.model.listing, .settings)
        XCTAssertFalse(store.isSaving)
        XCTAssertEqual(writes, 0)
    }

    func testAHeldReturnDoesNotFlipTheSettingAgain() async throws {
        var changes = 0
        let (controller, _) = try await openSettings(.stub(set: { _, _ in changes += 1 }))
        XCTAssertEqual(select("captions", in: controller)?.title, "Show captions")
        controller.chooseSelected(isKeyHeld: true)
        XCTAssertEqual(changes, 0)
        controller.chooseSelected()
        XCTAssertEqual(changes, 1)
    }

    func testAnOptionCanNotBePickedOnceItsSettingTurnsOff() async throws {
        let streaming = Aria_Daemon_V1_Settings.with {
            $0.outputMode = .insert
            $0.deliveryMode = .complete
        }
        let (controller, transport) = try await openSettings(.stub(), daemon: streaming)
        _ = select("deliver", in: controller)
        controller.chooseSelected()
        let stale = try XCTUnwrap(select("while speaking", in: controller))

        // Another client switches to an output that can't stream.
        transport.snapshots = [
            .with {
                $0.revision = 2
                $0.settings = streaming
                $0.streamingUnavailable = [
                    .with {
                        $0.outputMode = .insert
                        $0.reason = .copy
                    }
                ]
            }
        ]
        await settings?.sync()
        controller.run(stale)

        await eventually { !transport.sentUpdates.isEmpty }
        XCTAssertTrue(transport.sentUpdates.isEmpty)
        XCTAssertEqual(controller.model.items, [])
        XCTAssertEqual(controller.model.optionsHint, "Copying always delivers after recording stops.")
        controller.model.query = ""
        controller.escape()
        XCTAssertEqual(controller.model.selected?.command?.title, "Deliver", "Esc still finds its row")
    }

    func testTheModelListRemembersItOpenedFromAssistant() async throws {
        let (controller, _) = try await openSettings(.stub(), daemon: .with { $0.assistantID = .codex })
        controller.model.show(section: .settings(.pane(.general)))
        XCTAssertEqual(select("assistant", in: controller)?.action, .listModels)
        controller.chooseSelected()
        XCTAssertEqual(controller.model.listing, .models)
        XCTAssertNil(controller.model.section)
        try controller.model.receiveCodex()
        XCTAssertTrue(controller.model.cycleSection(by: 1))
        XCTAssertEqual(controller.model.selected?.command?.isChosen, true)
        controller.chooseSelected()
        XCTAssertEqual(controller.model.section, .settings(.pane(.general)))
        XCTAssertEqual(controller.model.selected?.command?.title, "Assistant")
        controller.chooseSelected()
        XCTAssertNil(controller.model.section)
        XCTAssertEqual(controller.model.sectionList?.sections, [])
        try controller.model.receiveCodex()
        XCTAssertTrue(controller.model.cycleSection(by: 1))
        controller.escape()
        XCTAssertEqual(controller.model.section, .settings(.pane(.general)))
        XCTAssertEqual(controller.model.query, "assistant")
        XCTAssertEqual(controller.model.selected?.command?.title, "Assistant")
    }

    func testEscGoesBackToTheRowThatWasClickedNotTheOneTheKeysWereOn() async throws {
        let (controller, _) = try await openSettings(.stub(), daemon: .with { $0.sttLanguage = "en" })
        let language = try XCTUnwrap(controller.model.commands.first { $0.title == "Language" })
        XCTAssertNotEqual(controller.model.selected?.command, language)
        controller.run(language)
        controller.escape()
        XCTAssertEqual(controller.model.selected?.command, language)
    }

    func testAPillKeepsTheSettingsToItsPageAndTheSearchGoesOn() async throws {
        let store = AllSettings.stub(keys: {
            [.stub("wake.enabled", .toggle), .stub("phone.port", .integer, defaultValue: .number(9850))]
        })
        let (controller, _) = try await openSettings(store, daemon: .init())
        try await waitForViews { controller.model.items.last?.command?.title == "Phone pairing port" }
        let sections = try XCTUnwrap(controller.model.sectionList?.sections)
        XCTAssertEqual(sections.first, .settings(.pane(.general)))
        XCTAssertEqual(sections.last, .settings(.file))
        XCTAssertFalse(sections.contains(.settings(.pane(.prompts))), "Prompts holds only a list")

        controller.model.query = "phone"
        controller.model.moveSelection(by: 2)
        controller.model.show(section: .settings(.pane(.phone)))
        XCTAssertEqual(controller.model.commands.map(\.title), ["Phone pairing", "Allow your iPhone to press Return"])
        XCTAssertEqual(controller.model.selected?.command?.title, "Phone pairing", "the first match again")
        XCTAssertNil(controller.model.commands.first?.detail, "the pill names the page")

        controller.model.show(section: .settings(.file))
        XCTAssertEqual(controller.model.query, "phone")
        XCTAssertEqual(controller.model.commands.map(\.title), ["Phone pairing port"])
    }

    func testLeavingTheSettingsSearchesHistoryAgainForTheTextLeftBehind() {
        let history = AppDelegate().history
        let controller = PaletteController.stub(history: history)
        controller.model.query = "sett"
        XCTAssertTrue(controller.press(Self.tab))
        XCTAssertEqual(controller.model.listing, .settings)

        // Turning Save history on there reads history from the start.
        history.filter(query: "", section: nil)
        controller.escape()

        XCTAssertEqual(controller.model.query, "sett")
        XCTAssertEqual(history.query, "sett")
    }

    func testEscapeRestoresTheParentButDoesNotStopOnAllSettings() async throws {
        let (controller, _) = try await openSettings(.stub(), daemon: .with { $0.sttLanguage = "en" })
        let next = PaletteTests.key("\t", .control, code: 48)
        for page in [SettingsPane.general, .recognition] {
            XCTAssertTrue(controller.press(next))
            XCTAssertEqual(controller.model.section, .settings(.pane(page)))
        }
        _ = select("language", in: controller)
        controller.chooseSelected()
        XCTAssertNil(controller.model.sectionList, "options have no sections")
        controller.escape()
        XCTAssertEqual(controller.model.section, .settings(.pane(.recognition)), "back to the same page")
        XCTAssertEqual(controller.model.selected?.command?.title, "Language")

        controller.escape()
        XCTAssertEqual(controller.model.query, "")
        XCTAssertEqual(controller.model.section, .settings(.pane(.recognition)))
        controller.escape()
        XCTAssertNil(controller.model.listing)
        XCTAssertEqual(controller.model.query, "/settings")
        XCTAssertEqual(controller.model.selected?.command, .settings)
    }

    func testCommandEscapeLeavesNestedOptionsWithoutChangingTheSetting() async throws {
        let (controller, transport) = try await openSettings(.stub(), daemon: .with { $0.sttLanguage = "en" })
        controller.model.show(section: .settings(.pane(.recognition)))
        _ = select("language", in: controller)
        controller.chooseSelected()
        XCTAssertEqual(controller.model.listing, .options(.row(.language)))
        controller.model.query = "French"
        XCTAssertTrue(controller.press(Self.key("\u{1B}", .command)))
        XCTAssertTrue(controller.model.escape(), "the search bar was already at the empty main search")
        XCTAssertTrue(transport.sentUpdates.isEmpty)
    }

    func testCommandCommaDoesNothingOnAKeyTheWindowDoesNotShow() async throws {
        var opened = 0
        let store = AllSettings.stub(keys: { [.stub("wake.enabled", .toggle)] })
        let (controller, _) = try await openSettings(store, daemon: .init(), openSettings: { _ in opened += 1 })
        try await waitForViews { controller.model.items.last?.command?.title == "Wake word" }
        _ = select("wake", in: controller)
        XCTAssertFalse(controller.actions.contains { $0.key == .settings })
        _ = controller.press(PaletteTests.key(",", .command))
        XCTAssertEqual(opened, 0)
    }

    func testASettingThatCanNotChangeHereOpensItsRow() async throws {
        let (controller, _) = try await openSettings(.stub(), daemon: .init())
        for (query, row) in [("keep audio", SettingsRow.keepAudio), ("speech model", .speechModel)] {
            XCTAssertEqual(select(query, in: controller)?.action, .openSettings(.row(row)))
        }
    }

    func testPickingAMicrophoneFromTheSettingsGoesBackToThem() async throws {
        let (controller, transport) = try await openSettings(
            .stub(), daemon: .with { $0.microphone = Microphones.automatic },
            answers: [.with { $0.microphone = Microphones.systemDefault }])
        XCTAssertEqual(select("microphone", in: controller)?.title, "Microphone")
        controller.chooseSelected()
        XCTAssertTrue(controller.model.isListingMicrophones)
        _ = select("system", in: controller)
        controller.chooseSelected()
        XCTAssertEqual(controller.model.listing, .settings)
        try await waitForViews { transport.sentUpdates.count == 1 }
        XCTAssertEqual(transport.sentUpdates[0].patch.microphone, Microphones.systemDefault)
    }

    func testARestartIsOfferedOnlyWhileASettingWaitsForOne() async throws {
        let (controller, _) = try await openSettings(.stub(), daemon: .init())
        var actions = PaletteActions(model: controller.model)
        XCTAssertFalse(actions.all.contains { $0.kind == .restartToApply })
        actions.needsRestart = true
        XCTAssertEqual(actions.all.first, PaletteAction(kind: .restartToApply, isInFooter: true, isEnabled: false))
        actions.canRestart = true
        XCTAssertEqual(actions.all.first?.isEnabled, true)
    }
}
