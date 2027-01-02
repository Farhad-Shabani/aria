import XCTest

@testable import Aria

@MainActor
final class AllSettingsTests: XCTestCase {
    private func value(_ key: String, in store: AllSettings) -> String? {
        store.list.first { $0.id == FileSetting(rawValue: key).map(Setting.ID.file) }?.control.value
    }

    private func flip(_ key: String, in store: AllSettings) {
        guard
            case .toggle(_, let edit)? = store.list.first(where: {
                $0.id == FileSetting(rawValue: key).map(Setting.ID.file)
            })?.control.kind
        else {
            return XCTFail("\(key) isn't a switch")
        }
        XCTAssertNil(store.apply(edit))
    }

    func testAReadBegunBeforeASaveDoesNotUndoIt() async {
        var isOn = false
        let gate = Gate()
        var reads = 0
        let store = AllSettings.stub(
            keys: {
                reads += 1
                let read = [SettingsKey.stub("wake.enabled", .toggle, value: .bool(isOn), isSet: true)]
                if reads == 2 { await gate.wait() }
                return read
            }, setKey: { _, literal in isOn = literal == "on" })
        await store.refresh()
        let slow = Task { await store.refreshKeys() }
        await gate.reached()

        flip("wake.enabled", in: store)
        XCTAssertEqual(value("wake.enabled", in: store), "On", "it shows at once")
        gate.open()
        await slow.value

        XCTAssertEqual(value("wake.enabled", in: store), "On")
    }

    func testChangesMadeDuringASaveAllLandInOrder() async {
        var file = ["wake.enabled": SettingsKeyValue.bool(false), "dictation.cleanup.fillers": .bool(false)]
        var written: [String] = []
        var local: [LocalSetting] = []
        let store = AllSettings.stub(
            set: { setting, _ in local.append(setting) },
            keys: { file.sorted { $0.key < $1.key }.map { .stub($0.key, .toggle, value: $0.value, isSet: true) } },
            setKey: { key, literal in
                await Task.yield()
                written.append("\(key) \(literal ?? "default")")
                file[key] = .bool(literal == "on")
            })
        await store.refresh()

        flip("wake.enabled", in: store)
        XCTAssertEqual(value("wake.enabled", in: store), "On", "it shows at once")
        flip("dictation.cleanup.fillers", in: store)
        flip("wake.enabled", in: store)
        XCTAssertNil(store.apply(.local(.captions, true)))
        await eventually { !store.isSaving }

        XCTAssertEqual(written, ["wake.enabled on", "dictation.cleanup.fillers on", "wake.enabled off"])
        XCTAssertEqual(local, [.captions])
        XCTAssertEqual(value("wake.enabled", in: store), "Off")
        XCTAssertEqual(value("dictation.cleanup.fillers", in: store), "On")
    }

    func testAChangeAnnouncedDuringTheReadAfterASaveIsReadToo() async {
        var isOn = false
        var reads = 0
        let gate = Gate()
        let store = AllSettings.stub(
            keys: {
                reads += 1
                let read = [SettingsKey.stub("wake.enabled", .toggle, value: .bool(isOn), isSet: true)]
                if reads == 2 { await gate.wait() }
                return read
            }, setKey: { _, literal in isOn = literal == "on" })
        await store.refresh()
        flip("wake.enabled", in: store)
        await gate.reached()

        isOn = false
        let announced = Task { await store.refreshKeys() }
        await Task.yield()
        gate.open()
        await announced.value

        XCTAssertEqual(value("wake.enabled", in: store), "Off")
    }

    func testACorrectedValueRetiresTheRefusalItReplaces() async {
        var threshold = 0.5
        let store = AllSettings.stub(
            keys: { [.stub("wake.threshold", .number, value: .number(threshold), isSet: true)] },
            setKey: { _, literal in
                guard let literal, let value = Double(literal), value <= 1 else {
                    throw SettingsRefusal(reason: .value)
                }
                threshold = value
            })
        await store.refresh()
        XCTAssertNil(store.apply(.file(.wakeWordStrictness, .number(2))))
        XCTAssertNil(store.apply(.file(.wakeWordStrictness, .number(0.7))))
        await store.refreshKeys()
        XCTAssertNil(store.failure)
        XCTAssertEqual(value("wake.threshold", in: store), "0.7")
    }

    func testAFileThatReadsAgainClearsItsFailure() async {
        var isReadable = false
        let store = AllSettings.stub(keys: {
            guard isReadable else { throw CancellationError() }
            return []
        })
        await store.refresh()
        XCTAssertEqual(store.failure, AllSettings.keysFailure)
        isReadable = true
        await store.refreshKeys()
        XCTAssertNil(store.failure)
    }

    func testOpeningTheSettingsAgainOffersNoValueFromTheLastVisit() async {
        let gate = Gate()
        var reads = 0
        let store = AllSettings.stub(keys: {
            reads += 1
            if reads == 2 { await gate.wait() }
            return [.stub("wake.enabled", .toggle, value: .bool(reads == 2), isSet: true)]
        })
        await store.refresh()
        XCTAssertEqual(value("wake.enabled", in: store), "Off")
        let opening = Task { await store.refresh() }
        await gate.reached()
        XCTAssertNil(value("wake.enabled", in: store))
        gate.open()
        await opening.value
        XCTAssertEqual(value("wake.enabled", in: store), "On")
    }

    func testChoosingAMicrophoneAsksAgainWhichOneRecords() async {
        var asked = 0
        let store = AllSettings.stub(microphones: {
            asked += 1
            return .init(microphones: [], current: nil)
        })
        let transport = FakeSettingsTransport()
        transport.snapshots = [.init()]
        transport.updates = [.with { $0.snapshot.settings.microphone = "airpods" }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        store.track(settings)
        await store.microphones.refresh()

        XCTAssertNil(store.apply(.daemon(\.microphone, "airpods")))
        await eventually { asked > 1 }

        XCTAssertEqual(asked, 2)
        XCTAssertEqual(settings.confirmed?.microphone, "airpods")
    }

    func testAllowReturnFollowsWhetherPairingRunsNotWhatWaitsForARestart() async {
        var key = SettingsKey.stub("phone.enabled", .toggle, value: .bool(true), isSet: true)
        let settings = DaemonSettings(transport: FakeSettingsTransport())
        let store = AllSettings.stub(keys: { [key] })
        store.track(settings)
        await store.refresh()
        XCTAssertEqual(store.control(.phonePairing)?.value, "On")
        key.awaitsRestart = true
        await store.refresh()
        XCTAssertEqual(store.control(.phonePairing)?.value, "Off")
    }

    func testPairingIsUnknownNotOffWhileNothingCanSay() async {
        struct Unreadable: Error {}
        let settings = DaemonSettings(transport: FakeSettingsTransport())
        await settings.sync()
        let store = AllSettings.stub(keys: { throw Unreadable() })
        store.track(settings)

        await store.refresh()

        XCTAssertEqual(store.control(.phonePairing)?.kind, .unknown)
        XCTAssertNil(store.control(.phonePairing)?.value)
        XCTAssertEqual(store.control(.phoneReturn)?.isEnabled, true, "nothing says pairing is off")
    }

    func testAnotherAppUndoingAChangeIsANoticeForBothSurfaces() async {
        let store = AllSettings.stub(status: .with { $0.reverted = ["memory.enabled"] })
        XCTAssertEqual(store.notices, [])
        await store.health.refresh()
        XCTAssertEqual(store.notices, [.reverted])
        XCTAssertNotNil(PaletteController.stub(allSettings: store).settingNotice)
    }

    func testAnUnchangedMicrophoneListDrawsNothingAgain() async {
        let store = AllSettings.stub()
        await store.microphones.refresh()
        var changes = 0
        let counting = store.objectWillChange.sink { changes += 1 }
        await store.microphones.refresh()
        XCTAssertEqual(changes, 0)
        counting.cancel()
    }

    func testAServerIsChangedOnlyOnceThePersonAgrees() async throws {
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings.providerEndpoint = "http://127.0.0.1:11434/v1/chat/completions" }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        let store = AllSettings.stub()
        store.track(settings)
        let same = SettingEdit.daemon(\.providerEndpoint, "http://127.0.0.1:11434/v1/chat/completions")
        let other = SettingEdit.daemon(\.providerEndpoint, "http://127.0.0.1:1234/v1/chat/completions")
        XCTAssertNil(same.consent(changing: settings.confirmed))

        let asked = try XCTUnwrap(store.apply(other))

        XCTAssertEqual(asked, AskedEdit(edit: other, consent: .modelServer("the server at 127.0.0.1:1234")))
        await Task.yield()
        XCTAssertTrue(transport.sentUpdates.isEmpty)
        XCTAssertNil(store.apply(asked.edit, hasConsent: true))
        await eventually { transport.sentUpdates.count == 1 }
        XCTAssertEqual(transport.sentUpdates.first?.patch.providerEndpoint, "http://127.0.0.1:1234/v1/chat/completions")
    }

    func testGoingBackToTheSavedServerAsksTooWhileAnotherIsOnItsWay() async throws {
        let saved = "http://127.0.0.1:11434/v1/chat/completions"
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings.providerEndpoint = saved }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        let store = AllSettings.stub()
        store.track(settings)
        transport.updateError = DaemonFailure.unavailable
        let other = SettingEdit.daemon(\.providerEndpoint, "http://127.0.0.1:1234/v1/chat/completions")
        XCTAssertNil(store.apply(other, hasConsent: true))
        await eventually { settings.hasUnsavedChange }

        XCTAssertNotNil(store.apply(.daemon(\.providerEndpoint, saved)))
    }

    func testAWatchedPairingThatCanNotSayIsUnknownWhateverTheFileHeld() async {
        let settings = DaemonSettings(transport: FakeSettingsTransport())
        let store = AllSettings.stub(keys: { [.stub("phone.enabled", .toggle, value: .bool(false), isSet: true)] })
        store.track(settings)
        let pairing = PhonePairing(
            poller: StatusPoller(client: FakeDaemonControl(), probeInterval: .milliseconds(1)),
            daemon: PairingDaemon(
                issueInvite: { throw DaemonFailure.unavailable }, setPairing: { _ in }, revokePhones: {},
                listPhones: { [] }, revokePhone: { _ in }))
        store.track(pairing)
        await store.refresh()
        XCTAssertEqual(store.control(.phonePairing)?.value, "Off")

        let watching = Task { await pairing.run() }
        await eventually { pairing.status == .daemonOff }

        XCTAssertEqual(store.control(.phonePairing)?.kind, .unknown)
        watching.cancel()
    }

    func testCancellationWaitsForTheSavedPairBeforeReplayingALanguage() async {
        for (didWrite, readFails) in [(false, false), (true, false), (false, true), (true, true)] {
            let before = SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "parakeet", language: "en")
            let after = SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "whisper-candle", language: "ja")
            let helper = Gate()
            let inspection = Gate()
            let setup = SetupStatus {
                await inspection.wait()
                if readFails { throw SetupClientError.failed("inspection failed") }
                return didWrite ? after : before
            }
            setup.show(before)
            let change = SttEngineChange(
                effects: .init(run: { _, _, _ in
                    await helper.wait()
                    try Task.checkCancellation()
                    return .init()
                }), runner: SetupRunner())
            let store = AllSettings.stub(setup: setup, engineChange: change)
            let transport = FakeSettingsTransport()
            let english = Aria_Daemon_V1_SettingsSnapshot.with { $0.settings.sttLanguage = "en" }
            transport.snapshots = [english, english, .with { $0.settings.sttLanguage = didWrite ? "ja" : "en" }]
            let settings = DaemonSettings(transport: transport)
            await settings.sync()
            store.track(settings)
            settings.setLanguage("de")
            await eventually { transport.sentUpdates.count == 1 && settings.hasUnsavedChange }

            store.changeSpeechModel("whisper-candle", language: "ja", installedOnly: false)
            await helper.reached()
            change.cancel()
            helper.open()
            await inspection.reached()
            await settings.sync()
            XCTAssertEqual(transport.sentUpdates.count, 1, "don't replay before inspection")
            inspection.open()
            await eventually { !change.isRunning }
            if readFails {
                XCTAssertEqual(settings.snapshot?.sttLanguage, "en", "the old inspection isn't a fresh read")
                XCTAssertFalse(settings.hasUnsavedChange)
                setup.show(didWrite ? after : before)
            }
            XCTAssertEqual(settings.snapshot?.sttLanguage, didWrite ? "ja" : "de")

            transport.updates = [.with { $0.snapshot.settings.sttLanguage = "de" }]
            await settings.sync()
            XCTAssertEqual(transport.sentUpdates.map(\.patch.sttLanguage), didWrite ? ["de"] : ["de", "de"])
            XCTAssertEqual(settings.confirmed?.sttLanguage, didWrite ? "ja" : "de")
        }
    }

    func testAnEarlierDaemonReplyCannotDisplaceANewerSwitchButAnOutsideEditCan() async {
        var inspections = [
            SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "parakeet", language: "de"),
            SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "whisper-candle", language: "ja"),
            SpeechModelsTests.speaking(SpeechModelsTests.mixed, running: "parakeet", language: "fr"),
        ]
        let setup = SetupStatus { inspections.removeFirst() }
        let change = SttEngineChange(effects: .init(run: { _, _, _ in .init() }), runner: SetupRunner())
        let store = AllSettings.stub(setup: setup, engineChange: change)
        let transport = FakeSettingsTransport()
        transport.snapshots = ["en", "de", "fr", "en"].map { language in
            .with { $0.settings.sttLanguage = language }
        }
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        store.track(settings)

        store.changeSpeechModel("parakeet", language: "de", installedOnly: true)
        await eventually { !change.isRunning }
        store.changeSpeechModel("whisper-candle", language: "ja", installedOnly: true)
        await eventually { !change.isRunning }
        await settings.sync()
        XCTAssertEqual(settings.confirmed?.sttLanguage, "de")
        XCTAssertEqual(store.control(.language)?.value, "Japanese")

        await setup.refresh()
        XCTAssertEqual(store.control(.language)?.value, "French")
        await settings.sync()
        await settings.sync()
        XCTAssertEqual(store.control(.language)?.value, "English", "the daemon acknowledged French")
    }

    func testAModelBeingChangedToShowsAtOnce() async {
        var inspection = Aria_Setup_V1_Inspection()
        inspection.defaults.sttEngineID = "parakeet"
        inspection.sttChoices = ["parakeet", "whisper"].map { id in
            .with {
                $0.id = id
                $0.label = id.capitalized
                $0.settable = true
            }
        }
        let setup = SetupStatus(inspect: { .init() })
        setup.show(inspection)
        let gate = Gate()
        let change = SttEngineChange(
            effects: .init(run: { _, _, _ in
                await gate.wait()
                return .init()
            }), runner: SetupRunner())
        let store = AllSettings.stub(setup: setup, engineChange: change)
        XCTAssertEqual(store.control(.speechModel)?.value, "Parakeet")

        change.start("whisper") {}

        XCTAssertEqual(store.control(.speechModel)?.value, "Whisper")
        await gate.reached()
        gate.open()
        await eventually { !change.isRunning }
        XCTAssertEqual(store.control(.speechModel)?.value, "Parakeet", "the inspection says what runs")
    }

    func testAMicrophoneListThatFailsIsAFailureNotANote() async {
        let transport = FakeSettingsTransport()
        transport.snapshots = [.init()]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        let store = AllSettings.stub(microphones: { throw DaemonFailure.unavailable })
        store.track(settings)
        await store.microphones.refresh()
        XCTAssertEqual(store.control(.microphone)?.failure, DaemonFailure.offlineMessage)
    }
}
