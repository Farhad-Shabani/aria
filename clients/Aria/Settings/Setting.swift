struct Setting: Equatable, Identifiable, Searchable {
    enum ID: Hashable {
        case row(SettingsRow)
        /// A page that holds a list, such as Prompts.
        case pane(SettingsPane)
        case file(FileSetting)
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

        var symbol: Symbol {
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
    let symbol: Symbol
    let keywords: [String]
    let control: SettingControl

    var row: SettingsRow? {
        if case .row(let row) = id { row } else { nil }
    }

    /// Nil where the Settings window doesn't show it.
    var destination: SettingsPaneRequest.Destination? {
        switch id {
        case .row(let row): .row(row)
        case .pane(let pane): .pane(pane)
        case .file: nil
        }
    }

    /// A picker of its own, for what neither a switch nor a list of options covers.
    enum Picker {
        case assistantModels, phonePairing, setup
    }

    var picker: Picker? { row?.picker }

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
        keywords = pane.keywords
        control = SettingControl(kind: .changesElsewhere(value: nil))
    }

    init(_ setting: FileSetting, key: SettingsKey) {
        id = .file(setting)
        title = setting.title
        section = .file
        symbol = Section.file.symbol
        // The guide and the file call it by its key, so `wake.threshold` and “wake threshold” find it.
        keywords = [key.path, String(key.path.map { $0 == "." || $0 == "_" ? " " : $0 })]
        control = key.control(of: setting)
    }

    /// Every setting once: the Settings window's rows in its order, its pages without rows, then
    /// what only the settings file holds.
    @MainActor static func all(values: SettingValues, keys: [SettingsKey]) -> [Setting] {
        let rows = SettingsRow.allCases.compactMap { row in
            row.control(in: values).map { Setting(row, control: $0) }
        }
        let panes = SettingsPane.sidebarGroups.flatMap { $0 }.filter { !$0.hasRows }
        let inFile = keys.compactMap { key in FileSetting(rawValue: key.path).map { Setting($0, key: key) } }
        return rows + panes.map { Setting($0) } + inFile
    }
}
