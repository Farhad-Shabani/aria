import Foundation

enum SettingsSearch {
    struct Result: Equatable {
        let pane: SettingsPane
        let rows: [SettingsRow]
    }

    /// The Settings window's pages with the rows `query` finds. Nil for a blank query. A page whose
    /// own title matches is listed even when it has no rows.
    static func results(for query: String, in settings: [Setting]) -> [Result]? {
        let needle = query.trimmingCharacters(in: .whitespaces)
        guard !needle.isEmpty else { return nil }
        let rows = settings.matching(needle).compactMap(\.row)
        return SettingsPane.sidebarGroups.flatMap { $0 }.compactMap { pane in
            let rows = rows.filter { $0.pane == pane }
            guard !rows.isEmpty || pane.title.localizedStandardContains(needle) else { return nil }
            return Result(pane: pane, rows: rows)
        }
    }
}
