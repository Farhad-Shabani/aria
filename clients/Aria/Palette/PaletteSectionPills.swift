import SwiftUI

/// Picks the history section the list keeps to.
struct PaletteSectionPills: View {
    let selected: HistorySection?
    let choose: (HistorySection?) -> Void

    var body: some View {
        HStack(spacing: 6) {
            pill(nil)
            ForEach(HistorySection.allCases, id: \.self) { pill($0) }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("History Sections")
    }

    private func pill(_ section: HistorySection?) -> some View {
        let isSelected = section == selected
        return Button {
            choose(section)
        } label: {
            Group {
                if let section {
                    Image(systemName: section.symbol)
                } else {
                    Text("All")
                }
            }
            .foregroundStyle(isSelected ? AnyShapeStyle(.background) : AnyShapeStyle(PaneInk.onChip))
            .font(.callout)
            .frame(width: 40, height: PaletteBarMetrics.pillHeight)
            .background(isSelected ? AnyShapeStyle(.primary) : AnyShapeStyle(PaneInk.chip), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .help(section?.title ?? "All History")
        .accessibilityLabel(section?.title ?? "All History")
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }
}
