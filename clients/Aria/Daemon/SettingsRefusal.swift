import Foundation

struct SettingsRefusal: LocalizedError, Equatable {
    let message: String

    var errorDescription: String? { message }

    /// Drops the line and column, which point into a draft of the file that nobody can open.
    init?(stderr: Data) {
        let text = String(decoding: stderr, as: UTF8.self)
        guard let refusal = text.firstMatch(of: /refused: (?:line \d+, column \d+: )?(.+)/) else { return nil }
        message = String(refusal.1)
    }
}
