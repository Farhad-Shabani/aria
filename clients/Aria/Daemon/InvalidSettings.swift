import Foundation

/// What `aria settings check --json` found wrong with the file.
struct InvalidSettings: Equatable, Sendable {
    /// Nil when the fault has no place in the file.
    let line: Int?

    init(line: Int?) {
        self.line = line
    }

    /// Nil for a valid file.
    init?(checkOutput stdout: Data) throws {
        struct Report: Decodable {
            struct Fault: Decodable { let line: Int? }
            let valid: Bool
            let error: Fault?
        }
        let report = try JSONDecoder().decode(Report.self, from: stdout)
        guard !report.valid else { return nil }
        line = report.error?.line
    }
}
