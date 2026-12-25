struct Setting: Equatable, Identifiable, Searchable {
    enum ID: Hashable {
        case row(SettingsRow)
        /// A page that holds a list, such as Prompts.
        case pane(SettingsPane)
        /// A key only the settings file holds.
        case key(String)
    }

    enum Section: Equatable {
        case pane(SettingsPane)
        case file

        static let all = SettingsPane.sidebarGroups.flatMap { $0 }.filter(\.hasRows).map(Section.pane) + [.file]

        var title: String {
            switch self {
            case .pane(let pane): pane.title
            case .file: "Settings File"
            }
        }

        var symbol: String {
            switch self {
            case .pane(let pane): pane.symbol
            case .file: "doc.text"
            }
        }
    }

    let id: ID
    let title: String
    /// Nil for a page itself, which no section holds.
    let section: Section?
    let symbol: String
    let keywords: [String]
    let control: SettingControl

    var row: SettingsRow? {
        if case .row(let row) = id { row } else { nil }
    }

    /// Nil for a key the Settings window doesn't show.
    var destination: SettingsPaneRequest.Destination? {
        switch id {
        case .row(let row): .row(row)
        case .pane(let pane): .pane(pane)
        case .key: nil
        }
    }

    /// A picker of its own, for what neither a switch nor a list of options covers.
    enum Picker {
        case assistantModels, phonePairing, setup
    }

    var picker: Picker? { row?.picker }

    /// Why it can't change now. A picker of its own says so itself.
    var offReason: String? { picker == nil ? control.offReason : nil }

    init(_ row: SettingsRow, control: SettingControl) {
        id = .row(row)
        title = row.title
        section = .pane(row.pane)
        symbol = row.pane.symbol
        keywords = row.keywords + [row.pane.title]
        self.control = control
    }

    init(_ pane: SettingsPane) {
        id = .pane(pane)
        title = pane.title
        section = nil
        symbol = pane.symbol
        keywords = []
        control = SettingControl(kind: .page(value: nil))
    }

    init(_ key: SettingsKey) {
        id = .key(key.path)
        title = key.path
        section = .file
        symbol = Section.file.symbol
        // So “wake threshold” finds `wake.threshold`.
        keywords = [String(key.path.map { $0 == "." || $0 == "_" ? " " : $0 }), key.help]
        control = key.control
    }

    /// Every setting once: the Settings window's rows in its order, its pages without rows, then
    /// the keys no row changes.
    @MainActor static func all(values: SettingValues, keys: [SettingsKey]) -> [Setting] {
        let rows = SettingsRow.allCases.compactMap { row in
            row.control(in: values).map { Setting(row, control: $0) }
        }
        let panes = SettingsPane.sidebarGroups.flatMap { $0 }.filter { !$0.hasRows }
        let shown = Set(SettingsRow.allCases.flatMap(\.fileKeys))
        return rows + panes.map(Setting.init) + keys.filter { !shown.contains($0.path) }.map(Setting.init)
    }
}
