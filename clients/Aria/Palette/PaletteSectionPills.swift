import SwiftUI

extension PaletteSection {
    var pillTitle: String { assistantID == .localModel ? "Local" : title }

    var icon: Image? {
        switch self {
        case .history(let section): Image(systemName: section.symbol)
        case .settings(let section): Image(systemName: section.symbol)
        case .models(.claudeCode, _): Image(.claudeMark)
        case .models(.codex, _): Image(.codexMark)
        case .models(.localModel, _): Image(systemName: "desktopcomputer")
        case .models(.antigravity, _): Image(.antigravityMark)
        case .models(.unspecified, _), .models(.UNRECOGNIZED, _): nil
        }
    }
}

/// Picks the section the list keeps to.
struct PaletteSectionPills: View {
    let list: PaletteSectionList
    let selected: PaletteSection?
    let choose: (PaletteSection?) -> Void

    var body: some View {
        HStack(spacing: 6) {
            pill(nil)
            ForEach(list.sections) { pill($0) }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(list.title) Sections")
    }

    private func pill(_ section: PaletteSection?) -> some View {
        PanePill(
            title: list.title(of: section), shortTitle: section?.pillTitle ?? "All", icon: section?.icon,
            isSelected: section == selected, namesSelected: list.namesSelected
        ) { choose(section) }
    }
}
