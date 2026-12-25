import Combine
import Foundation

@testable import Aria

extension AllSettings {
    /// Never reads or writes this Mac's own settings.
    static func stub(
        isOn: @escaping (LocalSetting) -> Bool = { _ in false },
        set: @escaping (LocalSetting, Bool) -> Void = { _, _ in },
        keys: @escaping () async throws -> [SettingsKey] = { [] },
        setKey: @escaping (String, String?) async throws -> Void = { _, _ in },
        setup: SetupStatus = SetupStatus(inspect: { .init() }),
        engineChange: SttEngineChange? = nil,
        microphones: @escaping @MainActor () async throws -> MicrophoneList = { .init(microphones: [], current: nil) },
        status: Aria_Daemon_V1_SettingsStatus = .init()
    ) -> AllSettings {
        AllSettings(
            voices: VoiceProfiles(
                effects: .init(list: { [] }, enroll: { _, _ in }, remove: { _ in }, setOwner: { _ in })),
            setup: setup,
            engineChange: engineChange
                ?? SttEngineChange(effects: .init(run: { _, _ in .init() }), runner: SetupRunner()),
            microphones: Microphones(
                fetch: microphones, defaults: UserDefaults(suiteName: "AllSettingsTests") ?? UserDefaults()),
            health: SettingsHealth(
                effects: .init(
                    status: { status }, reloadSettings: {},
                    settingsFile: .init(
                        path: { URL(filePath: "/dev/null") }, exists: { _ in true }, create: {},
                        openInTextEditor: { _ in }))),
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
