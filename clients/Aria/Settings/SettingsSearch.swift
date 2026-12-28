import Foundation

enum SettingsSearch {
    struct Result: Equatable {
        let pane: SettingsPane
        let rows: [SettingsRow]
    }

    /// The Settings window's pages with the rows `query` finds, in the sidebar's order. Nil for a
    /// blank query.
    static func results(for query: String, in settings: @autoclosure () -> [Setting]) -> [Result]? {
        let needle = query.trimmingCharacters(in: .whitespaces)
        guard !needle.isEmpty else { return nil }
        let found = settings().matching(needle)
        let rows = found.compactMap(\.row)
        return ([.stats] + SettingsPane.sidebarGroups.flatMap { $0 }).compactMap { pane in
            let rows = rows.filter { $0.pane == pane }
            guard !rows.isEmpty || found.contains(where: { $0.id == .pane(pane) }) else { return nil }
            return Result(pane: pane, rows: rows)
        }
    }
}
