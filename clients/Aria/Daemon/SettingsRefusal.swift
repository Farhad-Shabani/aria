import Foundation

/// Why `aria settings set` or `reset` changed nothing.
struct SettingsRefusal: LocalizedError, Equatable {
    enum Reason: String, Decodable {
        case arguments, value
        case fileInvalid = "file_invalid"
        case fileReadOnly = "file_read_only"
        case fileBusy = "file_busy"
    }

    let reason: Reason
    /// Another key whose value rules this one out.
    var dependsOn: String?
    /// Where the settings file is invalid.
    var line: Int?
    /// The CLI's own words, for the log only.
    var message = ""

    var errorDescription: String? { message }

    func notice(changing key: String, to value: SettingsKeyValue?, help: String) -> String {
        switch reason {
        case .value:
            // Some pairs are only valid together, so neither can go first.
            if let dependsOn { return "\(key) and \(dependsOn) go together. Change both in your settings file." }
            guard let value else { return "Aria needs a value for \(key). \(help)" }
            return "Aria can’t use “\(value.text)” for \(key). \(help)"
        case .fileInvalid:
            let fix = line.map { "Fix line \($0)" } ?? "Fix it"
            return "Your settings file isn’t valid. \(fix), then try again."
        case .fileReadOnly: return SettingsAttention.readOnly.message
        case .fileBusy: return "Another app is changing your settings file. Try again."
        case .arguments: return "Aria couldn’t change \(key). Try again."
        }
    }
}

extension SettingsRefusal {
    private struct Report: Decodable {
        struct Fault: Decodable {
            let reason: Reason
            let dependsOn: String?
            let line: Int?
            let message: String

            enum CodingKeys: String, CodingKey {
                case reason, line, message
                case dependsOn = "depends_on"
            }
        }
        let error: Fault?
    }

    /// Nil when `report` isn't a refusal.
    init?(report: Data) {
        guard let fault = try? JSONDecoder().decode(Report.self, from: report).error else { return nil }
        self.init(
            reason: fault.reason, dependsOn: fault.dependsOn, line: fault.reason == .fileInvalid ? fault.line : nil,
            message: fault.message)
    }
}
