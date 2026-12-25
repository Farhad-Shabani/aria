import Combine
import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "SettingsStore")

/// Reads and changes every setting, for the Settings window and the search bar alike.
@MainActor
final class SettingsStore: ObservableObject {
    struct Effects {
        var isOn: (LocalSetting) -> Bool
        var set: (LocalSetting, Bool) -> Void
        /// Reads again what macOS changes without telling.
        var refreshLocal: () -> Void
        /// Fires when something else changes a local setting, as Sparkle's own window can.
        var localChanges: AnyPublisher<Void, Never>
        var keys: () async throws -> [SettingsKey]
        /// Nil goes back to the default.
        var setKey: (_ path: String, _ literal: String?) async throws -> Void
    }

    static let keysFailure = "Aria couldn’t read the settings file’s other keys."

    let microphones = Microphones()
    private let effects: Effects
    private let voices: VoiceProfiles
    private let setup: SetupStatus
    private var daemon: DaemonSettings?
    private var pairing: PhonePairing?
    @Published private var keys: [SettingsKey] = []
    /// Why the last change to a key, or the last read of them, failed.
    @Published private(set) var failure: String?
    @Published private(set) var isSaving = false
    private var changes: Set<AnyCancellable> = []

    init(voices: VoiceProfiles, setup: SetupStatus, effects: Effects) {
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
        let models = setup.speechModels
        return SettingValues(
            daemon: daemon?.snapshot,
            streamingUnavailable: daemon?.streamingUnavailable ?? [],
            transcriptsDir: daemon?.transcriptsDir ?? "",
            assistantName: daemon?.assistantName,
            local: Set(LocalSetting.allCases.filter(effects.isOn)),
            microphones: microphones.list,
            microphoneNames: microphones.names,
            microphoneFailure: microphones.failure,
            speechModel: models.current.flatMap(models.model)?.label,
            downloadedBytes: setup.downloadedModels.total,
            hasOwnerVoice: voices.hasOwner,
            ownVoiceSummary: voices.ownVoiceSummary,
            isPhonePairingOn: pairing?.knownIsOn ?? (keys.first { $0.path == "phone.enabled" }?.value == .bool(true)),
            canSwitchPhonePairing: pairing?.canSwitch ?? false)
    }

    /// Nil when this Mac or daemon doesn't offer the setting.
    func control(_ row: SettingsRow) -> SettingControl? { row.control(in: values) }

    var all: [Setting] { Setting.all(values: values, keys: keys) }

    /// A change the daemon hasn't taken.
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

    /// Reads what nothing announces: the login item, voices, and the keys only the file holds.
    func refresh() async {
        failure = nil
        refreshLocal()
        async let voices: Void = voices.refresh()
        await readKeys()
        await voices
    }

    private func readKeys() async {
        do {
            keys = try await effects.keys()
        } catch {
            log.error("Reading the settings keys failed: \(String(describing: error), privacy: .private)")
            failure = Self.keysFailure
        }
    }

    /// Returns false, changing nothing, when the person has to agree first.
    func apply(_ edit: SettingEdit, hasConsent: Bool = false) -> Bool {
        guard hasConsent || !edit.needsConsent else { return false }
        failure = nil
        switch edit {
        case .local(let setting, let isOn):
            objectWillChange.send()
            effects.set(setting, isOn)
        case .daemon(let patch):
            guard let daemon else { return true }
            Task { await daemon.set { patch.apply(to: &$0) } }
        case .phonePairing(let isOn):
            guard let pairing else { return true }
            Task { await pairing.turn(on: isOn) }
        case .file(let key, let literal):
            write(key, literal)
        }
        return true
    }

    private func write(_ key: String, _ literal: String?) {
        guard !isSaving else { return }
        isSaving = true
        Task {
            defer { isSaving = false }
            do {
                try await effects.setKey(key, literal)
                await readKeys()
            } catch let refusal as SettingsRefusal {
                failure = refusal.message
            } catch {
                log.error("Changing a settings key failed: \(String(describing: error), privacy: .private)")
                failure = "Aria couldn’t change \(key). Try again."
            }
        }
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
