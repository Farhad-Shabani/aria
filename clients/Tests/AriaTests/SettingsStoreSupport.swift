import Combine
import Foundation

@testable import Aria

extension SettingsStore {
    /// Never reads or writes this Mac's own settings.
    static func stub(
        isOn: @escaping (LocalSetting) -> Bool = { _ in false },
        set: @escaping (LocalSetting, Bool) -> Void = { _, _ in },
        keys: @escaping () async throws -> [SettingsKey] = { [] },
        setKey: @escaping (String, String?) async throws -> Void = { _, _ in },
        setup: SetupStatus = SetupStatus(inspect: { .init() }),
        microphones: @escaping @MainActor () async throws -> MicrophoneList = { .init(microphones: [], current: nil) }
    ) -> SettingsStore {
        SettingsStore(
            voices: VoiceProfiles(
                effects: .init(list: { [] }, enroll: { _, _ in }, remove: { _ in }, setOwner: { _ in })),
            setup: setup,
            microphones: Microphones(
                fetch: microphones, defaults: UserDefaults(suiteName: "SettingsStoreTests") ?? UserDefaults()),
            effects: .init(
                isOn: isOn, set: set, refreshLocal: {}, localChanges: Empty().eraseToAnyPublisher(), keys: keys,
                setKey: setKey))
    }
}

extension SettingsKey {
    static func stub(
        _ path: String, _ kind: Kind, value: SettingsKeyValue? = nil, defaultValue: SettingsKeyValue? = nil,
        isSet: Bool = false
    ) -> SettingsKey {
        SettingsKey(
            path: path, kind: kind, value: value ?? defaultValue, defaultValue: defaultValue, isSet: isSet,
            help: "About \(path).")
    }
}
