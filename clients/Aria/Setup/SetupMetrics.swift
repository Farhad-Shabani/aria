import SwiftUI

/// Sizes setup's pages share, so a change to one reaches them all.
enum SetupMetrics {
    static let cardRadius: CGFloat = 14
    /// Buttons and fields.
    static let controlRadius: CGFloat = 8
    static let rowInset: CGFloat = 16
    static let rowPadding: CGFloat = 10
    /// A `StepDrawing`'s canvas, and the least height a card leaves for any
    /// drawing. The keyboard drawings run taller.
    static let drawingSize = CGSize(width: 220, height: 84)
    /// Between a page's title and its caption.
    static let titleGap: CGFloat = 10
    /// Between a field and the notes under it.
    static let fieldNoteGap: CGFloat = 8
    /// Between the lines of a section footer.
    static let footerSpacing: CGFloat = 4
    static let disabledOpacity = 0.4
}
