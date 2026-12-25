import Foundation

/// One change to a setting, whoever stores it.
enum SettingEdit: Equatable {
    case daemon(Aria_Daemon_V1_SettingsPatch)
    case local(LocalSetting, Bool)
    case phonePairing(Bool)
    /// A key only the settings file holds. `literal` is as `aria settings set` reads it, and nil
    /// goes back to the default.
    case file(key: String, literal: String?)

    static func daemon<Value>(
        _ field: WritableKeyPath<Aria_Daemon_V1_SettingsPatch, Value>, _ value: Value
    ) -> SettingEdit {
        var patch = Aria_Daemon_V1_SettingsPatch()
        patch[keyPath: field] = value
        return .daemon(patch)
    }

    /// Turning Memory on sends text off the Mac, so the person agrees first.
    var needsConsent: Bool {
        if case .daemon(let patch) = self { patch.hasMemoryEnabled && patch.memoryEnabled } else { false }
    }
}

struct SettingOption: Equatable, Identifiable {
    let id: String
    let title: String
    let isChosen: Bool
    let edit: SettingEdit
}

/// What a setting holds and how it changes. The Settings window and the search bar both draw it.
struct SettingControl: Equatable {
    enum Kind: Equatable {
        /// `edit` flips it.
        case toggle(isOn: Bool, edit: SettingEdit)
        case options([SettingOption])
        case entry(SettingEntry)
        /// Changes only on its own page in Settings.
        case page(value: String?)
    }

    let kind: Kind
    /// Explains the setting, or what its value leads to.
    var note: String?
    /// Why it can't change now. Nil while it can.
    var offReason: String?

    var isEnabled: Bool { offReason == nil }

    var value: String? {
        switch kind {
        case .toggle(let isOn, _): isOn ? "On" : "Off"
        case .options(let options): options.first(where: \.isChosen)?.title
        case .entry(let entry): entry.value
        case .page(let value): value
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

/// A setting that takes a typed value.
struct SettingEntry: Equatable {
    enum Target: Equatable {
        case speakingRate
        case integer(key: String)
        case number(key: String)
        case text(key: String)
    }

    let target: Target
    /// Nil while nothing is set.
    let value: String?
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
            let rounded = DictationEdits.roundedSpeakingRate(rate)
            title = DictationEdits.speakingRateTitle(rounded)
            edit = .daemon(\.ttsRate, rounded)
        case .integer(let key):
            guard let number = Int(text) else { return nil }
            title = String(number)
            edit = .file(key: key, literal: title)
        case .number(let key):
            guard let number = Double(text), number.isFinite else { return nil }
            title = text
            edit = .file(key: key, literal: "\(number)")
        case .text(let key):
            title = text
            edit = .file(key: key, literal: SettingsKey.quoted(text))
        }
        return SettingOption(id: "typed", title: "Set to “\(title)”", isChosen: false, edit: edit)
    }
}
