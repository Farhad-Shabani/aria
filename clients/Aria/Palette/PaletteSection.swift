enum PaletteSection: Equatable {
    case history(HistorySection)
    case settings(Setting.Section)

    var title: String {
        switch self {
        case .history(let section): section.title
        case .settings(let section): section.title
        }
    }

    var symbol: String {
        switch self {
        case .history(let section): section.symbol
        case .settings(let section): section.symbol
        }
    }
}

/// A list that divides into sections, one pill each.
struct PaletteSectionList: Equatable {
    static let history = PaletteSectionList(
        title: "History", sections: HistorySection.allCases.map(PaletteSection.history), keepsSearch: false,
        namesSelected: false)
    /// A search goes on, since a setting's page is often the unknown. The pages have too many symbols
    /// to tell apart, so the selected pill says its name.
    static let settings = PaletteSectionList(
        title: "Settings", sections: Setting.Section.all.map(PaletteSection.settings), keepsSearch: true,
        namesSelected: true)

    let title: String
    let sections: [PaletteSection]
    let keepsSearch: Bool
    let namesSelected: Bool

    /// `nil` is every section.
    func title(of section: PaletteSection?) -> String { section?.title ?? "All \(title)" }
}
