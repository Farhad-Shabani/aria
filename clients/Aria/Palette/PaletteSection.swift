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

    private static let modelOrder = Aria_Daemon_V1_AssistantId.supported.filter { $0 != .localModel } + [.localModel]

    static func models(in catalog: ModelCatalog) -> PaletteSectionList {
        let sections = modelOrder.compactMap { id in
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
