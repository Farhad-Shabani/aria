import Combine
import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SettingsStore")

/// Reads settings and applies each `SettingEdit`, for the Settings window and the search bar alike.
@MainActor
final class SettingsStore: ObservableObject {
    struct Effects {
        var isOn: (LocalSetting) -> Bool
        var set: (LocalSetting, Bool) -> Void
        /// Reads again what macOS changes without telling.
        var refreshLocal: () -> Void
        /// Fires when the login item or an update setting changes, as Sparkle's own window can do.
        var localChanges: AnyPublisher<Void, Never>
        var keys: () async throws -> [SettingsKey]
        /// Nil goes back to the default.
        var setKey: (_ path: String, _ literal: String?) async throws -> Void
    }

    static let keysFailure = "Aria couldn’t read the settings file’s other keys."

    let microphones: Microphones
    private let effects: Effects
    private let voices: VoiceProfiles
    private let setup: SetupStatus
    private var daemon: DaemonSettings?
    private var pairing: PhonePairing?
    @Published private var file: [SettingsKey] = []
    private struct KeyWrite {
        let key: String
        let value: SettingsKeyValue?
    }
    /// Changes the file doesn't hold yet, oldest first.
    @Published private var writes: [KeyWrite] = []
    private var needsRead = false
    /// The one loop that runs `writes` and reads the keys, so a read never spans one of them.
    private var syncing: Task<Void, Never>?
    @Published private var refusal: (key: String, message: String)?
    @Published private var isFileUnreadable = false
    private var changes: Set<AnyCancellable> = []

    init(voices: VoiceProfiles, setup: SetupStatus, microphones: Microphones, effects: Effects) {
        self.microphones = microphones
        self.voices = voices
        self.setup = setup
        self.effects = effects
        follow(voices)
        follow(setup)
        follow(microphones)
        effects.localChanges.sink { [weak self] in self?.objectWillChange.send() }.store(in: &changes)
        NotificationCenter.default.publisher(for: UserDefaults.didChangeNotification)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in self?.objectWillChange.send() }
            .store(in: &changes)
    }

    /// The app scene owns the daemon's settings and phone pairing, so they arrive after init.
    func track(_ daemon: DaemonSettings) {
        self.daemon = daemon
        follow(daemon)
        // Only a new list says which device a new choice records on.
        daemon.$snapshot
            .compactMap { [weak daemon] _ in daemon?.confirmed?.microphone }
            .removeDuplicates()
            .sink { [microphones] _ in
                guard microphones.list != nil else { return }
                Task { await microphones.refresh() }
            }
            .store(in: &changes)
    }

    func track(_ pairing: PhonePairing) {
        self.pairing = pairing
        follow(pairing)
    }

    private func follow<Source: ObservableObject>(_ source: Source) {
        source.objectWillChange
            .sink { [weak self] _ in self?.objectWillChange.send() }
            .store(in: &changes)
    }

    private var values: SettingValues {
        SettingValues(
            daemon: daemon?.snapshot,
            streamingUnavailable: daemon?.streamingUnavailable ?? [],
            transcriptsDir: daemon?.transcriptsDir ?? "",
            assistantName: daemon?.assistantName,
            local: Set(LocalSetting.allCases.filter(effects.isOn)),
            microphones: microphones.list,
            microphoneNames: microphones.names,
            microphoneFailure: microphones.failure,
            speechModels: setup.speechModels,
            runsOn: setup.sttRunsOn,
            downloadedBytes: setup.downloadedModels.total,
            hasOwnerVoice: voices.hasOwner,
            ownVoiceSummary: voices.ownVoiceSummary,
            isPhonePairingOn: pairing?.watchedIsOn ?? file.first { $0.path == "phone.enabled" }?.isOnNow ?? false,
            canSwitchPhonePairing: pairing?.canSwitch ?? false)
    }

    /// Nil when this Mac or daemon doesn't offer the setting.
    func control(_ row: SettingsRow) -> SettingControl? { row.control(in: values) }

    var all: [Setting] { Setting.all(values: values, keys: keys) }

    /// The file's keys, with the changes on their way to it.
    private var keys: [SettingsKey] {
        file.map { key in
            writes.last { $0.key == key.path }.map { key.holding($0.value) } ?? key
        }
    }

    var isSaving: Bool { !writes.isEmpty }

    var failure: String? { refusal?.message ?? (isFileUnreadable ? Self.keysFailure : nil) }

    var attention: SettingsAttention? {
        guard let daemon else { return nil }
        return SettingsAttention.all(
            status: nil, isReadOnly: daemon.isReadOnlyFailure,
            hasUnsavedChange: daemon.hasUnsavedChange && !daemon.isReadOnlyFailure
        ).first
    }

    func refreshLocal() {
        objectWillChange.send()
        effects.refreshLocal()
    }

    /// Reads what doesn't announce its changes to the app, and the keys only the file holds.
    func refresh() async {
        refusal = nil
        // What the file held at the last visit may be long out of date.
        if !isSaving { file = [] }
        refreshLocal()
        async let voices: Void = voices.refresh()
        await refreshKeys()
        await voices
    }

    /// Reads the file again, after any change on its way to it.
    func refreshKeys() async {
        needsRead = true
        await syncFile().value
    }

    @discardableResult
    private func syncFile() -> Task<Void, Never> {
        if let syncing { return syncing }
        let task = Task {
            while needsRead || !writes.isEmpty {
                if let next = writes.first { await write(next) } else { await read() }
            }
            syncing = nil
        }
        syncing = task
        return task
    }

    private func write(_ change: KeyWrite) async {
        do {
            try await effects.setKey(change.key, change.value?.literal)
            file = file.map { $0.path == change.key ? $0.holding(change.value) : $0 }
            if refusal?.key == change.key { refusal = nil }
        } catch let error as SettingsRefusal {
            refusal = (change.key, error.message)
        } catch {
            log.error("Changing a settings key failed: \(String(describing: error), privacy: .private)")
            refusal = (change.key, "Aria couldn’t change \(change.key). Try again.")
        }
        writes.removeFirst()
        needsRead = true
    }

    private func read() async {
        needsRead = false
        do {
            file = try await effects.keys()
            isFileUnreadable = false
        } catch {
            log.error("Reading the settings keys failed: \(String(describing: error), privacy: .private)")
            file = []
            isFileUnreadable = true
        }
    }

    /// Returns false, changing nothing, when the person has to agree first.
    func apply(_ edit: SettingEdit, hasConsent: Bool = false) -> Bool {
        guard hasConsent || !edit.needsConsent else { return false }
        refusal = nil
        switch edit {
        case .local(let setting, let isOn):
            objectWillChange.send()
            effects.set(setting, isOn)
        case .daemon(let patch):
            Task { await daemon?.set { patch.apply(to: &$0) } }
        case .phonePairing(let isOn):
            Task { await pairing?.turn(on: isOn) }
        case .file(let key, let value):
            writes.append(KeyWrite(key: key, value: value))
            syncFile()
        }
        return true
    }
}

extension SettingsStore.Effects {
    @MainActor static func live(loginItem: LoginItem, updates: UpdateController) -> Self {
        .init(
            isOn: { setting in
                if let preference = setting.preference {
                    return UserDefaults.standard.object(forKey: preference.key) as? Bool ?? preference.isOnByDefault
                }
                return switch setting {
                case .openAtLogin: loginItem.isEnabled
                case .checkForUpdates: updates.checksAutomatically
                case .installUpdates: updates.installsAutomatically
                case .statusPill, .glass, .inlinePreview, .captions: false
                }
            },
            set: { setting, isOn in
                if let preference = setting.preference {
                    UserDefaults.standard.set(isOn, forKey: preference.key)
                    return
                }
                switch setting {
                case .openAtLogin: loginItem.set(enabled: isOn)
                case .checkForUpdates: updates.setChecksAutomatically(isOn)
                case .installUpdates: updates.setInstallsAutomatically(isOn)
                case .statusPill, .glass, .inlinePreview, .captions: break
                }
            },
            refreshLocal: { loginItem.refresh() },
            localChanges: loginItem.objectWillChange.merge(with: updates.objectWillChange).eraseToAnyPublisher(),
            keys: { try await DaemonProcess.settingsKeys() },
            setKey: { path, literal in try await DaemonProcess.setSetting(path, to: literal) })
    }
}
