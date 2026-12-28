import SwiftUI

struct PanePill: View {
    let title: String
    var shortTitle: String?
    /// Without one, the title always shows.
    let icon: Image?
    let isSelected: Bool
    let namesSelected: Bool
    let choose: () -> Void

    var body: some View {
        Button(action: choose) {
            HStack(spacing: 6) {
                if let icon {
                    icon.accessibilityHidden(true)
                    if isSelected, namesSelected { Text(shortTitle ?? title).padding(.trailing, 4) }
                } else {
                    Text(shortTitle ?? title)
                }
            }
            .foregroundStyle(isSelected ? AnyShapeStyle(.background) : AnyShapeStyle(PaneInk.onChip))
            .font(.callout)
            .lineLimit(1)
            .padding(.horizontal, 8)
            .frame(minWidth: 40)
            .frame(height: PaneMetrics.pillHeight)
            .background(isSelected ? AnyShapeStyle(.primary) : AnyShapeStyle(PaneInk.chip), in: Capsule())
            .contentShape(Capsule())
        }
        .buttonStyle(.plain)
        .help(title)
        .accessibilityLabel(title)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }
}
