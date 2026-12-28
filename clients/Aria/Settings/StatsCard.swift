import SwiftUI

private enum Layout {
    static let overhang: CGFloat = 6
    static let shape = RoundedRectangle(cornerRadius: 10, style: .continuous)
}

/// Native selection would fill the entire sidebar header with the accent color.
struct StatsCard: View {
    let daemon: DaemonState
    let isSelected: Bool
    let open: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: open) {
            SidebarHeader { DaemonStatusLabel(state: daemon) }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, Layout.overhang)
                .background(fill, in: Layout.shape)
                .contentShape(Layout.shape)
        }
        .buttonStyle(.plain)
        .padding(.horizontal, -Layout.overhang)
        .onHover { isHovered = $0 }
        .help("Your stats")
        .accessibilityLabel("Aria \(SettingsPane.stats.title)")
        .accessibilityValue(daemon.statusLine)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }

    /// The sidebar blends away a faint `.primary` fill.
    private var fill: some ShapeStyle {
        PaneInk.selection.opacity(isSelected ? 1 : isHovered ? 0.5 : 0)
    }
}
