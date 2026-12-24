import SwiftUI

/// Marks the current block on a page of text. Every block keeps the inset, so
/// text doesn't shift as focus moves.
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
