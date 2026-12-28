import SwiftUI

struct PanelKeyCap: View {
    private static let minSide: CGFloat = 18
    private static let smallMinSide: CGFloat = 15
    private static let cornerRadius: CGFloat = 4

    private let key: String
    @Environment(\.controlSize) private var controlSize

    var body: some View {
        let side = controlSize == .small ? Self.smallMinSide : Self.minSide
        Text(key)
            .font(.caption.weight(.semibold))
            .monospacedDigit()
            .foregroundStyle(PaneInk.onChip)
            // A two-glyph key such as ⌘↩ would otherwise wrap in a tight footer.
            .fixedSize()
            .padding(.horizontal, 4)
            .frame(minWidth: side, minHeight: side)
            .background(PaneInk.chip, in: RoundedRectangle(cornerRadius: Self.cornerRadius))
    }
}

extension PanelKeyCap {
    init(_ key: String) {
        self.key = key
    }
}
