import Foundation

/// A key of the settings file, as `aria settings` reports it.
struct SettingsKey: Equatable {
    enum Kind: Equatable {
        case toggle
        case choice([String])
        case integer
        case number
        case text
        /// Changes only in the file itself.
        case list
    }

    static let phoneEnabled = "phone.enabled"

    let path: String
    let kind: Kind
    /// The file's value, or the default. Nil when no single value stands for the default.
    var value: SettingsKeyValue?
    let defaultValue: SettingsKeyValue?
    /// Whether the file holds it, rather than the default applying.
    var isSet: Bool
    /// Whether the running daemon started with another value, which it uses until a restart.
    var awaitsRestart = false

    /// The key as it reads once `value` is stored. Nil goes back to the default.
    func holding(_ value: SettingsKeyValue?) -> SettingsKey {
        var key = self
        key.value = value ?? defaultValue
        key.isSet = value != nil
        return key
    }

    /// Whether the running daemon has a switch on, whatever the file says it will use next.
    var isOnNow: Bool { (value == .bool(true)) != awaitsRestart }

    /// How `setting`, which this key holds, reads and changes.
    func control(of setting: FileSetting) -> SettingControl {
        let note = [setting.help, setting.accepts].compactMap(\.self).joined(separator: " ")
        return SettingControl(kind: controlKind(of: setting), note: note)
    }

    private func controlKind(of setting: FileSetting) -> SettingControl.Kind {
        switch kind {
        case .toggle:
            let isOn = value == .bool(true)
            return .toggle(isOn: isOn, edit: .file(setting, .bool(!isOn)))
        case .choice(let words):
            return .options(
                [defaultOption(of: setting)]
                    + words.map { word in
                        SettingOption(
                            id: word, title: FileSetting.title(ofChoice: word),
                            isChosen: isSet && value == .text(word), edit: .file(setting, .text(word)))
                    })
        case .integer: return .entry(entry(.integer(setting), of: setting))
        case .number: return .entry(entry(.number(setting), of: setting))
        case .text: return .entry(entry(.text(setting), of: setting))
        case .list: return .changesElsewhere(value: value?.text)
        }
    }

    private func defaultOption(of setting: FileSetting) -> SettingOption {
        var name = defaultValue?.text
        if case .choice = kind { name = name.map(FileSetting.title(ofChoice:)) }
        return SettingOption(
            id: "default", title: name.map { "Default (\($0))" } ?? "Default", isChosen: !isSet,
            edit: .file(setting, nil))
    }

    private func entry(_ target: SettingEntry.Target, of setting: FileSetting) -> SettingEntry {
        let defaultOption = defaultOption(of: setting)
        guard isSet, let value else {
            return SettingEntry(target: target, value: defaultOption.title, options: [defaultOption])
        }
        let current = SettingOption(id: "current", title: value.text, isChosen: true, edit: .file(setting, value))
        return SettingEntry(target: target, value: value.text, options: [current, defaultOption])
    }
}

enum SettingsKeyValue: Equatable, Decodable {
    case bool(Bool)
    case number(Double)
    case text(String)
    case list([String])
    /// A table, which has its own page in Settings.
    case table

    init(from decoder: any Decoder) throws {
        let container = try decoder.singleValueContainer()
        if let bool = try? container.decode(Bool.self) {
            self = .bool(bool)
        } else if let number = try? container.decode(Double.self) {
            self = .number(number)
        } else if let text = try? container.decode(String.self) {
            self = .text(text)
        } else if let list = try? container.decode([String].self) {
            self = .list(list)
        } else {
            self = .table
        }
    }

    var text: String {
        switch self {
        case .bool(let isOn): isOn ? "On" : "Off"
        case .number(let number): Int(exactly: number).map(String.init) ?? String(number)
        case .text(let text): text
        case .list(let entries): entries.isEmpty ? "None" : entries.joined(separator: ", ")
        case .table: ""
        }
    }

    /// As `aria settings set` reads it.
    var literal: String {
        switch self {
        case .bool(let isOn): isOn ? "on" : "off"
        case .text(let text): Self.quoted(text)
        case .number, .list, .table: text
        }
    }

    /// `text` as a TOML string, so a word such as `123` stays text.
    private static func quoted(_ text: String) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        guard let data = try? encoder.encode(text) else { return "\"\"" }
        return String(decoding: data, as: UTF8.self)
    }
}

extension SettingsKey {
    private struct Row: Decodable {
        let key: String
        let value: SettingsKeyValue?
        let state: String
        let awaitsRestart: Bool
        let isOffered: Bool

        enum CodingKeys: String, CodingKey {
            case key, value, state
            case awaitsRestart = "restart_required"
            case isOffered = "offered"
        }
    }

    private struct Property: Decodable {
        let type: String?
        let words: [String]?
        let defaultValue: SettingsKeyValue?
        let properties: [String: Property]?

        enum CodingKeys: String, CodingKey {
            case type
            case words = "enum"
            case defaultValue = "default"
            case properties
        }

        /// Nil for a table, and for a shape only its own page edits.
        var kind: Kind? {
            if let words { return .choice(words) }
            return switch type {
            case "boolean": .toggle
            case "integer": .integer
            case "number": .number
            case "string": .text
            case "array": .list
            default: nil
            }
        }
    }

    /// Leaves out tables and shortcuts, which only their own pages edit, and keys that do nothing here.
    static func all(shown: Data, schema: Data) throws -> [SettingsKey] {
        let decoder = JSONDecoder()
        let root = try decoder.decode(Property.self, from: schema)
        return try decoder.decode([Row].self, from: shown).compactMap { row in
            guard row.isOffered else { return nil }
            let property = row.key.split(separator: ".").reduce(root as Property?) { table, name in
                table?.properties?[String(name)]
            }
            guard let property, let kind = property.kind else { return nil }
            return SettingsKey(
                path: row.key, kind: kind, value: row.value, defaultValue: property.defaultValue,
                isSet: row.state == "set", awaitsRestart: row.awaitsRestart)
        }
    }
}
