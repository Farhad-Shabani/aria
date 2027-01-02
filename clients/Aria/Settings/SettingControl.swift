import Foundation

enum SettingEdit: Equatable {
    case daemon(Aria_Daemon_V1_SettingsPatch)
    case language(String)
    case speechModel(SpeechModels.Model, language: String)
    case local(LocalSetting, Bool)
    case phonePairing(Bool)
    /// A key only the settings file holds. Nil goes back to the default.
    case file(FileSetting, SettingsKeyValue?)

    static func daemon<Value>(
        _ field: WritableKeyPath<Aria_Daemon_V1_SettingsPatch, Value>, _ value: Value
    ) -> SettingEdit {
        var patch = Aria_Daemon_V1_SettingsPatch()
        patch[keyPath: field] = value
        return .daemon(patch)
    }

    static func speakingRate(_ rate: Double) -> SettingEdit {
        .daemon(\.ttsRate, DictationEdits.roundedSpeakingRate(rate))
    }

    /// What the person agrees to before `settings` change this way. Nil when it needs no asking.
    func consent(changing settings: Aria_Daemon_V1_Settings?) -> SettingConsent? {
        guard case .daemon(let patch) = self else { return nil }
        if patch.hasMemoryEnabled, patch.memoryEnabled { return .memory }
        guard patch.changesModelServer(of: settings) else { return nil }
        return .modelServer("the server at \(ProviderEndpoint.address(of: patch.providerEndpoint))")
    }
}

extension Aria_Daemon_V1_SettingsPatch {
    func changesModelServer(of settings: Aria_Daemon_V1_Settings?) -> Bool {
        hasProviderEndpoint && !providerEndpoint.isEmpty && providerEndpoint != settings?.providerEndpoint
    }
}

struct SettingOption: Equatable, Identifiable {
    let id: String
    let title: String
    let isChosen: Bool
    let edit: SettingEdit
    var downloadSize: String?
}

/// What a setting holds and how it changes. The Settings window and the search bar both draw it.
struct SettingControl: Equatable {
    enum Kind: Equatable {
        /// `edit` flips it.
        case toggle(isOn: Bool, edit: SettingEdit)
        case options([SettingOption])
        case entry(SettingEntry)
        /// Has nothing to switch, pick, or type here, such as a folder.
        case changesElsewhere(value: String?)
        /// Nothing has said yet what it holds.
        case unknown
    }

    let kind: Kind
    var note: String?
    /// Why it can't change now. Nil while it can.
    var offReason: String?
    /// What went wrong reading it.
    var failure: String?
    /// Whether a change to it is still landing. It can't change again until then.
    var isBusy = false

    var isEnabled: Bool { offReason == nil && !isBusy }

    /// What to say about it while nothing went wrong.
    var explanation: String? { offReason ?? note }

    var value: String? {
        switch kind {
        case .toggle(let isOn, _): isOn ? "On" : "Off"
        case .options(let options): options.first(where: \.isChosen)?.title
        case .entry(let entry): entry.value
        case .changesElsewhere(let value): value
        case .unknown: nil
        }
    }

    static func toggle(
        _ field: WritableKeyPath<Aria_Daemon_V1_SettingsPatch, Bool>, isOn: Bool, note: String? = nil,
        offReason: String? = nil
    ) -> SettingControl {
        SettingControl(kind: .toggle(isOn: isOn, edit: .daemon(field, !isOn)), note: note, offReason: offReason)
    }

    static func options<Value: Equatable>(
        _ field: WritableKeyPath<Aria_Daemon_V1_SettingsPatch, Value>, _ values: [Value], chosen: Value,
        note: String? = nil, offReason: String? = nil, title: (Value) -> String
    ) -> SettingControl {
        let options = values.map { value in
            SettingOption(
                id: "\(value)", title: title(value), isChosen: value == chosen, edit: .daemon(field, value))
        }
        return SettingControl(kind: .options(options), note: note, offReason: offReason)
    }
}

struct SettingEntry: Equatable {
    enum Target: Equatable {
        case speakingRate
        case integer(FileSetting)
        case number(FileSetting)
        case text(FileSetting)
    }

    let target: Target
    let value: String
    /// Values offered without typing, the current one among them.
    let options: [SettingOption]

    var hint: String {
        switch target {
        case .speakingRate, .integer, .number: "Type a number"
        case .text: "Type a value"
        }
    }

    /// Nil when `text` can't be a value here. The CLI still checks what a key allows.
    func option(typing text: String) -> SettingOption? {
        let text = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return nil }
        let edit: SettingEdit
        let title: String
        switch target {
        case .speakingRate:
            guard let rate = Double(text), DictationEdits.speakingRateRange.contains(rate) else { return nil }
            title = DictationEdits.speakingRateTitle(DictationEdits.roundedSpeakingRate(rate))
            edit = .speakingRate(rate)
        case .integer(let setting):
            guard let number = Int(text) else { return nil }
            title = text
            edit = .file(setting, .number(Double(number)))
        case .number(let setting):
            guard let number = Double(text), number.isFinite else { return nil }
            title = text
            edit = .file(setting, .number(number))
        case .text(let setting):
            title = text
            edit = .file(setting, .text(text))
        }
        return SettingOption(id: "typed", title: "Set to “\(title)”", isChosen: false, edit: edit)
    }
}
