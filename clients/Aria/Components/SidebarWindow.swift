import SwiftUI

private enum Layout {
    static let width: CGFloat = 700
    static let minimumHeight: CGFloat = 540
    static let sidebarWidth: CGFloat = 200
}

/// Its scene needs `sidebarWindowScene()`, or the sidebar stops short of
/// the top of the window.
struct SidebarWindow<Sidebar: View, Detail: View>: View {
    var sidebarWidth = Layout.sidebarWidth
    @ViewBuilder let sidebar: Sidebar
    @ViewBuilder let detail: Detail
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        // Always both columns, as System Settings shows them.
        NavigationSplitView(columnVisibility: .constant(.all)) {
            sidebar
                .frame(minWidth: sidebarWidth)
                .toolbar(removing: .sidebarToggle)
                .night(BrandColor.haze, isOn: colorScheme == .dark)
        } detail: {
            detail
                .formStyle(.grouped)
                .night(BrandColor.deep, isOn: colorScheme == .dark)
                .toolbar(removing: .title)
                .softToolbarEdge()
        }
        .frame(width: Layout.width)
        .frame(minHeight: Layout.minimumHeight)
        // A menu bar app is not active, so its window would open behind others.
        .onAppear { NSApplication.shared.activate() }
    }
}

extension View {
    /// Setup's graphite under a dark window, so Settings sits in the same night. Light stays system.
    fileprivate func night(_ ground: BrandColor, isOn: Bool) -> some View {
        scrollContentBackground(isOn ? .hidden : .automatic)
            .background(isOn ? AnyShapeStyle(ground) : AnyShapeStyle(.clear))
    }

    /// A pane that doesn't scroll, as a list of items, would otherwise get the toolbar's own gray.
    @ViewBuilder
    fileprivate func softToolbarEdge() -> some View {
        let bare = toolbarBackgroundVisibility(.hidden, for: .windowToolbar)
        if #available(macOS 26, *) {
            bare.scrollEdgeEffectStyle(.soft, for: .vertical)
        } else {
            bare
        }
    }
}
