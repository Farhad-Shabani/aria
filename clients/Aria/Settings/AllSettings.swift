import Combine
import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "AllSettings")

/// Reads settings and applies each `SettingEdit`, for the Settings window and the search bar alike.
@MainActor
final class AllSettings: ObservableObject {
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

    static let keysFailure = "Aria couldn’t read your settings file. Try again."

    let microphones: Microphones
    let health: SettingsHealth
    private let effects: Effects
    private let voices: VoiceProfiles
    private let setup: SetupStatus
    private let engineChange: SttEngineChange
    private var daemon: DaemonSettings?
    private var pairing: PhonePairing?
    @Published private var file: [SettingsKey] = []
    private struct KeyWrite {
        let setting: FileSetting
        let value: SettingsKeyValue?
    }
    /// Changes the file doesn't hold yet, oldest first.
    @Published private var writes: [KeyWrite] = []
    private var needsRead = false
    /// The one loop that runs `writes` and reads the keys, so a read never spans one of them.
    private var syncing: Task<Void, Never>?
    @Published private var refusal: (setting: FileSetting, message: String)?
    @Published private var isFileUnreadable = false
    private var changes: Set<AnyCancellable> = []

    init(
        voices: VoiceProfiles, setup: SetupStatus, engineChange: SttEngineChange, microphones: Microphones,
        health: SettingsHealth, effects: Effects
    ) {
        self.microphones = microphones
        self.health = health
        self.voices = voices
        self.setup = setup
        self.engineChange = engineChange
        self.effects = effects
        follow(voices)
        follow(setup)
        setup.$speechModels
            .sink { [weak self] models in
                guard let self, !engineChange.isRunning, let engine = models.current else { return }
                daemon?.inspectedSpeechModel(engine, language: models.language)
            }
            .store(in: &changes)
        follow(microphones)
        follow(health)
        // Download progress doesn't change the palette's rows.
        engineChange.objectWillChange
            .receive(on: DispatchQueue.main)
            .map { [engineChange] in (engineChange.runningEngine, engineChange.failureMessage) }
            .removeDuplicates(by: ==)
            .sink { [weak self] _ in self?.objectWillChange.send() }
            .store(in: &changes)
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
            assistantInUse: daemon?.assistantInUse,
            hasDaemonFailed: daemon?.loadFailure != nil,
            local: Set(LocalSetting.allCases.filter(effects.isOn)),
            microphones: microphones.list,
            microphoneNames: microphones.names,
            microphoneFailure: microphones.failure,
            speechModels: setup.speechModels,
            runsOn: setup.sttRunsOn,
            downloadedBytes: setup.downloadedModels.total,
            hasOwnerVoice: voices.hasOwner,
            ownVoiceSummary: voices.ownVoiceSummary,
            isPhonePairingOn: isPhonePairingOn,
            isPhonePairingBusy: pairing?.isBusy ?? false,
            changingSpeechModel: engineChange.runningEngine,
            speechModelFailure: engineChange.language == nil ? nil : engineChange.failureMessage,
            offersStats: offersStats)
    }

    /// The file answers only while nothing asks the daemon, since it may have been read long ago.
    private var isPhonePairingOn: Bool? {
        if let pairing, pairing.isWatched || pairing.isOn != nil { return pairing.isOn }
        return file.first { $0.path == SettingsKey.phoneEnabled }?.isOnNow
    }

    /// Nil when this Mac or daemon doesn't offer the setting.
    func control(_ row: SettingsRow) -> SettingControl? { row.control(in: values) }

    var list: [Setting] { Setting.all(values: values, keys: keys) }

    /// The file's keys, with the changes on their way to it.
    private var keys: [SettingsKey] {
        file.map { key in
            writes.last { $0.setting.rawValue == key.path }.map { key.holding($0.value) } ?? key
        }
    }

    var isSaving: Bool { !writes.isEmpty }

    var offersStats: Bool { daemon?.offersStats ?? false }

    var failure: String? { refusal?.message ?? (isFileUnreadable ? Self.keysFailure : nil) }

    /// What to tell the person about saving settings, problems first.
    var notices: [SettingsAttention] {
        SettingsAttention.all(
            status: health.status, isReadOnly: daemon?.isReadOnlyFailure ?? false,
            hasUnsavedChange: daemon?.hasUnsavedChange ?? false)
    }

    func refreshLocal() {
        objectWillChange.send()
        effects.refreshLocal()
    }

    /// Reads what doesn't announce its changes to the app, and the keys only the file holds.
    func refresh() async {
        forgetRefusal()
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
            try await effects.setKey(change.setting.rawValue, change.value?.literal)
            file = file.map { $0.path == change.setting.rawValue ? $0.holding(change.value) : $0 }
            if refusal?.setting == change.setting { refusal = nil }
        } catch let error as SettingsRefusal {
            log.error("A settings key was refused: \(error.message, privacy: .private)")
            refusal = (change.setting, error.notice(changing: change.setting, to: change.value))
        } catch {
            log.error("Changing a settings key failed: \(String(describing: error), privacy: .private)")
            refusal = (change.setting, SettingsRefusal.unexplained(changing: change.setting))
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

    private func forgetRefusal() {
        if refusal != nil { refusal = nil }
    }

    /// For a change made from the newest settings, such as one to a list.
    func edit(_ edit: @escaping DaemonSettings.Edit) async {
        forgetRefusal()
        await daemon?.edit(edit)
    }

    func changeSpeechModel(_ id: String, language: String?, installedOnly: Bool) {
        engineChange.start(id, language: language, installedOnly: installedOnly, replacingLanguageIn: daemon) {
            [setup, daemon] in
            if let models = await setup.refreshSpeechModels(), let engine = models.current {
                daemon?.inspectedSpeechModel(engine, language: models.language)
            }
        }
    }

    /// Changes nothing and returns what to ask when the person has to agree first.
    func apply(_ edit: SettingEdit, hasConsent: Bool = false) -> AskedEdit? {
        // What shows, since a change still on its way counts as made.
        if !hasConsent, let consent = edit.consent(changing: daemon?.snapshot) {
            return AskedEdit(edit: edit, consent: consent)
        }
        forgetRefusal()
        switch edit {
        case .local(let setting, let isOn):
            objectWillChange.send()
            effects.set(setting, isOn)
        case .daemon(let patch):
            Task { await daemon?.set { patch.apply(to: &$0) } }
        case .language(let language):
            engineChange.forgetFailure()
            daemon?.setLanguage(language)
        case .speechModel(let model, let language):
            changeSpeechModel(model.id, language: language, installedOnly: true)
        case .phonePairing(let isOn):
            Task { await pairing?.turn(on: isOn) }
        case .file(let setting, let value):
            writes.append(KeyWrite(setting: setting, value: value))
            syncFile()
        }
        return nil
    }
}

extension AllSettings.Effects {
    @MainActor static func live(loginItem: LoginItem, updates: UpdateController) -> Self {
        .init(
            isOn: { setting in
                switch setting.holder {
                case .preference(let key, let isOnByDefault):
                    UserDefaults.standard.object(forKey: key) as? Bool ?? isOnByDefault
                case .loginItem: loginItem.isEnabled
                case .updateChecks: updates.checksAutomatically
                case .updateInstalls: updates.installsAutomatically
                }
            },
            set: { setting, isOn in
                switch setting.holder {
                case .preference(let key, _): UserDefaults.standard.set(isOn, forKey: key)
                case .loginItem: loginItem.set(enabled: isOn)
                case .updateChecks: updates.setChecksAutomatically(isOn)
                case .updateInstalls: updates.setInstallsAutomatically(isOn)
                }
            },
            refreshLocal: { loginItem.refresh() },
            localChanges: loginItem.objectWillChange.merge(with: updates.objectWillChange).eraseToAnyPublisher(),
            keys: { try await DaemonProcess.settingsKeys() },
            setKey: { path, literal in try await DaemonProcess.setSetting(path, to: literal) })
    }
}
