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

    let path: String
    let kind: Kind
    /// The value in effect. Nil when no single value stands for the default.
    let value: SettingsKeyValue?
    let defaultValue: SettingsKeyValue?
    /// Whether the file holds it, rather than the default applying.
    let isSet: Bool
    let help: String

    /// `text` as a TOML string, so a word such as `123` stays text.
    static func quoted(_ text: String) -> String {
        let encoder = JSONEncoder()
        encoder.outputFormatting = .withoutEscapingSlashes
        guard let data = try? encoder.encode(text) else { return "\"\"" }
        return String(decoding: data, as: UTF8.self)
    }

    var control: SettingControl {
        SettingControl(kind: controlKind, note: help)
    }

    private var controlKind: SettingControl.Kind {
        switch kind {
        case .toggle:
            let isOn = value == .bool(true)
            return .toggle(isOn: isOn, edit: .file(key: path, literal: isOn ? "off" : "on"))
        case .choice(let words):
            return .options(
                [defaultOption]
                    + words.map { word in
                        SettingOption(
                            id: word, title: word, isChosen: isSet && value == .text(word),
                            edit: .file(key: path, literal: Self.quoted(word)))
                    })
        case .integer: return .entry(entry(.integer(key: path)))
        case .number: return .entry(entry(.number(key: path)))
        case .text: return .entry(entry(.text(key: path)))
        case .list: return .page(value: value?.text)
        }
    }

    private var defaultOption: SettingOption {
        SettingOption(
            id: "default", title: defaultValue.map { "Default (\($0.text))" } ?? "Default", isChosen: !isSet,
            edit: .file(key: path, literal: nil))
    }

    private func entry(_ target: SettingEntry.Target) -> SettingEntry {
        guard isSet, let value else {
            return SettingEntry(target: target, value: defaultOption.title, options: [defaultOption])
        }
        let current = SettingOption(
            id: "current", title: value.text, isChosen: true, edit: .file(key: path, literal: value.literal))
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

    fileprivate var literal: String {
        if case .text(let text) = self { SettingsKey.quoted(text) } else { text }
    }
}

extension SettingsKey {
    private struct Row: Decodable {
        let key: String
        let value: SettingsKeyValue?
        let state: String
        let description: String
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

    /// The keys that `aria settings show --json` lists and `aria settings schema` describes.
    static func all(shown: Data, schema: Data) throws -> [SettingsKey] {
        let decoder = JSONDecoder()
        let root = try decoder.decode(Property.self, from: schema)
        return try decoder.decode([Row].self, from: shown).compactMap { row in
            let property = row.key.split(separator: ".").reduce(root as Property?) { table, name in
                table?.properties?[String(name)]
            }
            guard let property, let kind = property.kind else { return nil }
            return SettingsKey(
                path: row.key, kind: kind, value: row.value, defaultValue: property.defaultValue,
                isSet: row.state == "set", help: row.description)
        }
    }
}
