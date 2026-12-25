import XCTest

@testable import Aria

@MainActor
final class SettingsStoreTests: XCTestCase {
    private func value(_ key: String, in store: SettingsStore) -> String? {
        store.all.first { $0.id == .key(key) }?.control.value
    }

    private func flip(_ key: String, in store: SettingsStore) {
        guard case .toggle(_, let edit)? = store.all.first(where: { $0.id == .key(key) })?.control.kind else {
            return XCTFail("\(key) isn't a switch")
        }
        XCTAssertTrue(store.apply(edit))
    }

    func testAReadBegunBeforeASaveDoesNotUndoIt() async {
        var isOn = false
        let gate = Gate()
        var reads = 0
        let store = SettingsStore.stub(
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
        let store = SettingsStore.stub(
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
        XCTAssertTrue(store.apply(.local(.captions, true)))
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
        let store = SettingsStore.stub(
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
        let store = SettingsStore.stub(
            keys: { [.stub("wake.threshold", .number, value: .number(threshold), isSet: true)] },
            setKey: { _, literal in
                guard let literal, let value = Double(literal), value <= 1 else {
                    throw try XCTUnwrap(SettingsRefusal(stderr: Data("refused: too high".utf8)))
                }
                threshold = value
            })
        await store.refresh()
        XCTAssertTrue(store.apply(.file(key: "wake.threshold", .number(2))))
        XCTAssertTrue(store.apply(.file(key: "wake.threshold", .number(0.7))))
        await store.refreshKeys()
        XCTAssertNil(store.failure)
        XCTAssertEqual(value("wake.threshold", in: store), "0.7")
    }

    func testAFileThatReadsAgainClearsItsFailure() async {
        var isReadable = false
        let store = SettingsStore.stub(keys: {
            guard isReadable else { throw CancellationError() }
            return []
        })
        await store.refresh()
        XCTAssertEqual(store.failure, SettingsStore.keysFailure)
        isReadable = true
        await store.refreshKeys()
        XCTAssertNil(store.failure)
    }

    func testOpeningTheSettingsAgainOffersNoValueFromTheLastVisit() async {
        let gate = Gate()
        var reads = 0
        let store = SettingsStore.stub(keys: {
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
        let store = SettingsStore.stub(microphones: {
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

        XCTAssertTrue(store.apply(.daemon(\.microphone, "airpods")))
        await eventually { asked > 1 }

        XCTAssertEqual(asked, 2)
        XCTAssertEqual(settings.confirmed?.microphone, "airpods")
    }

    func testAllowReturnFollowsWhetherPairingRunsNotWhatWaitsForARestart() async {
        var key = SettingsKey.stub("phone.enabled", .toggle, value: .bool(true), isSet: true)
        let settings = DaemonSettings(transport: FakeSettingsTransport())
        let store = SettingsStore.stub(keys: { [key] })
        store.track(settings)
        await store.refresh()
        XCTAssertEqual(store.control(.phonePairing)?.value, "On")
        key.awaitsRestart = true
        await store.refresh()
        XCTAssertEqual(store.control(.phonePairing)?.value, "Off")
    }
}
