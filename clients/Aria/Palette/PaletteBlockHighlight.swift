import SwiftUI

struct PaletteBlockHighlight: ViewModifier {
    static let inset: CGFloat = 8
    static let verticalMargin = PageLayout.verticalInset - inset

    let isFocused: Bool

    func body(content: Content) -> some View {
        content
            .padding(Self.inset)
            .selectionFill(isFocused)
            .accessibilityAddTraits(isFocused ? .isSelected : [])
    }
}
