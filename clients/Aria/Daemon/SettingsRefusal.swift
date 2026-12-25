import Foundation

/// Why `aria settings` wouldn't store a value.
struct SettingsRefusal: LocalizedError, Equatable {
    let message: String

    var errorDescription: String? { message }

    /// Nil unless `stderr` holds a refusal. The place it names is in a draft of the file, which
    /// nobody can open, so it goes.
    init?(stderr: Data) {
        let text = String(decoding: stderr, as: UTF8.self)
        guard let refusal = text.firstMatch(of: /refused: (?:line \d+, column \d+: )?(.+)/) else { return nil }
        message = String(refusal.1)
    }
}
