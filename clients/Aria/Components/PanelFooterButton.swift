import SwiftUI

struct PanelFooterButton: View {
    static let inset: CGFloat = 6

    let title: String
    let key: PanelKey
    var alternateKey: PanelKey?
    var role: ButtonRole?
    let action: () -> Void

    var body: some View {
        Button(role: role, action: action) {
            HStack(spacing: 6) {
                if role == .destructive { Text(title).foregroundStyle(PaneFailure()) } else { Text(title) }
                if let alternateKey {
                    PanelKeyCap(alternateKey.label).accessibilityHidden(true)
                }
                PanelKeyCap(key.label).accessibilityHidden(true)
            }
            .padding(.horizontal, Self.inset)
            .frame(minHeight: PaneMetrics.pillHeight)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}
