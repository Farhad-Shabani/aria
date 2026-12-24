import SwiftUI

struct PaletteSendButton: View {
    let title: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Label(title, systemImage: "arrow.up")
                .labelStyle(.iconOnly)
                .paletteBarButton(on: PaneInk.action)
        }
        .buttonStyle(.plain)
        .help(title)
        .padding(.trailing, PaletteBarMetrics.listInset)
    }
}
