import SwiftUI

struct UnreadDot: View {
    var body: some View {
        Circle().fill(.tint).frame(width: 6, height: 6)
            .accessibilityHidden(true)
    }
}

struct DismissAnnouncementButton: View {
    let dismiss: () -> Void

    var body: some View {
        Button("Dismiss Announcement", systemImage: "xmark", action: dismiss)
            .labelStyle(.iconOnly)
            .accessibilityLabel("Dismiss announcement")
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help("Dismiss announcement")
    }
}
