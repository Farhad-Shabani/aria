import SwiftUI

struct PaletteAnnouncementRow: View {
    let item: ReleaseAnnouncement
    let open: () -> Void
    let dismiss: () -> Void

    var body: some View {
        HStack(spacing: PaletteRowMetrics.columnSpacing) {
            Button(action: open) {
                HStack {
                    UnreadDot()
                    Text(item.summary).foregroundStyle(PaneInk.dim)
                    Text("Review").fixedSize()
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint("Opens \(item.destination.title) in Settings.")
            DismissButton(title: "Dismiss announcement", dismiss: dismiss)
        }
        .font(.callout)
        .lineLimit(1)
        .layoutPriority(1)
    }
}
