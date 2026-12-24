import SwiftUI

struct PaletteBackButton: View {
    static let side: CGFloat = 26

    let action: () -> Void

    var body: some View {
        Button(action: action) {
            Image(systemName: "chevron.left")
                .frame(width: Self.side, height: Self.side)
                .background(PaneInk.chip, in: Circle())
        }
        .buttonStyle(.plain)
        .help("Back")
        .accessibilityLabel("Back")
    }
}
