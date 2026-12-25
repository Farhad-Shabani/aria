enum PaletteSection: Equatable, Identifiable {
    case history(HistorySection)
    case settings(Setting.Section)
    case models(Aria_Daemon_V1_AssistantId, name: String)

    var id: String {
        if let assistantID { "assistant-\(assistantID.rawValue)" } else { title }
    }

    var title: String {
        switch self {
        case .history(let section): section.title
        case .settings(let section): section.title
        case .models(_, let name): name
        }
    }

    var symbol: String? {
        switch self {
        case .history(let section): section.symbol
        case .settings(let section): section.symbol
        case .models: nil
        }
    }

    var assistantID: Aria_Daemon_V1_AssistantId? {
        if case .models(let id, _) = self { id } else { nil }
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

    static func models(in catalog: ModelCatalog) -> PaletteSectionList {
        // Discovery replies race. Keep the same order as the assistant picker.
        let sections = Aria_Daemon_V1_AssistantId.supported.compactMap { id in
            catalog.assistantName(for: id).map { PaletteSection.models(id, name: $0) }
        }
        return PaletteSectionList(title: "Models", sections: sections, keepsSearch: true, namesSelected: true)
    }

    let title: String
    let sections: [PaletteSection]
    let keepsSearch: Bool
    let namesSelected: Bool

    /// `nil` is every section.
    func title(of section: PaletteSection?) -> String { section?.title ?? "All \(title)" }
}
