import SwiftUI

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
                if let section, let symbol = section.symbol {
                    Image(systemName: symbol).accessibilityHidden(true)
                    if isSelected, list.namesSelected { Text(section.title).padding(.trailing, 4) }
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
