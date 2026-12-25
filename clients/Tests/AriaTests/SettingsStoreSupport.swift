import Combine

@testable import Aria

extension SettingsStore {
    /// Never reads or writes this Mac's own settings.
    static func stub(
        isOn: @escaping (LocalSetting) -> Bool = { _ in false },
        set: @escaping (LocalSetting, Bool) -> Void = { _, _ in },
        keys: @escaping () async throws -> [SettingsKey] = { [] },
        setKey: @escaping (String, String?) async throws -> Void = { _, _ in }
    ) -> SettingsStore {
        SettingsStore(
            voices: VoiceProfiles(
                effects: .init(list: { [] }, enroll: { _, _ in }, remove: { _ in }, setOwner: { _ in })),
            setup: SetupStatus(inspect: { .init() }),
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
