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
        let isSelected = section == selected
        let title = list.title(of: section)
        return Button {
            choose(section)
        } label: {
            HStack(spacing: 6) {
                if let section, let icon = section.icon {
                    icon.accessibilityHidden(true)
                    if isSelected, list.namesSelected { Text(section.pillTitle).padding(.trailing, 4) }
                } else {
                    Text(section?.title ?? "All")
                }
            }
            .foregroundStyle(isSelected ? AnyShapeStyle(.background) : AnyShapeStyle(PaneInk.onChip))
            .font(.callout)
            .lineLimit(1)
            .padding(.horizontal, 8)
            .frame(minWidth: 40)
            .frame(height: PaletteBarMetrics.pillHeight)
            .background(isSelected ? AnyShapeStyle(.primary) : AnyShapeStyle(PaneInk.chip), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .help(title)
        .accessibilityLabel(title)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }
}
