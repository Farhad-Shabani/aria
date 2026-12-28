import SwiftUI

enum CallMetrics {
    // The status pill's own size, as PillSizeTests checks.
    static let pillHeight: CGFloat = 33
    static let gap: CGFloat = 7
    static let markInset: CGFloat = 9
    static let dot: CGFloat = 6
    static let pillControl: CGFloat = 21
    static let barControl: CGFloat = 22
    static let words = Font.callout.weight(.medium)
    static let button = Font.subheadline.weight(.medium)
    static let title = Font.callout.weight(.semibold)
    static let text = Font.body
    static let small = Font.footnote
    static let symbol = Font.caption2.weight(.bold)
    static let pageInset: CGFloat = 16
    static let footerInset: CGFloat = 8
    static let footerHeight = PaneMetrics.pillHeight + footerInset
    static let margin: CGFloat = 12

    /// A button needs less room at the round end. In the bar, words end where the page's text does.
    static func wordInset(in form: CallForm) -> CGFloat { form == .pill ? 13 : pageInset }
    static func control(in form: CallForm) -> CGFloat { form == .pill ? pillControl : barControl }
    static func inset(in form: CallForm) -> CGFloat {
        ((form == .pill ? pillHeight : PaneLayout.call.barHeight) - control(in: form)) / 2
    }
}

enum CallForm {
    case pill, bar
}

extension TranscriptStyle {
    static let panel = TranscriptStyle(
        text: CallMetrics.text,
        speaker: CallMetrics.button.weight(.semibold),
        stamp: CallMetrics.small, lineSpacing: 3, speakerGap: 6, stampWidth: 46, stampSpacing: 8,
        inset: CallMetrics.pageInset)
}
