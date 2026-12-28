import SwiftUI

enum CallMetrics {
    // The status pill's own size, as PillSizeTests checks.
    static let pillHeight: CGFloat = 33
    static let gap: CGFloat = 7
    static let markInset: CGFloat = 9
    static let dot: CGFloat = 6
    static let pillControl: CGFloat = 21
    static let words = Font.callout.weight(.medium)
    static let small = Font.footnote
    static let symbol = Font.caption2.weight(.bold)
    static let margin: CGFloat = 12

    static func height(of form: CallForm) -> CGFloat {
        switch form {
        case .pill: pillHeight
        case .open(let size): size.layout.barHeight
        }
    }

    static func wordInset(in form: CallForm) -> CGFloat {
        switch form {
        case .pill: 13
        case .open(let size): size.wordInset
        }
    }

    static func control(in form: CallForm) -> CGFloat {
        switch form {
        case .pill: pillControl
        case .open(let size): size.control
        }
    }

    static func button(in form: CallForm) -> Font {
        (form == .open(.large) ? Font.callout : .subheadline).weight(.medium)
    }

    static func inset(in form: CallForm) -> CGFloat { (height(of: form) - control(in: form)) / 2 }
}

enum CallForm: Equatable {
    case pill
    case open(CallPageSize)
}

enum CallPageSize {
    case corner, large

    var other: CallPageSize { self == .corner ? .large : .corner }

    var layout: PaneLayout { self == .corner ? .call : .palette }
    var transcript: TranscriptStyle { self == .corner ? .panel : .page }

    var title: Font { self == .corner ? .callout.weight(.semibold) : .headline }
    var symbol: Font { self == .corner ? CallMetrics.symbol : .title3 }
    var footerControl: ControlSize { self == .corner ? .small : .regular }

    var control: CGFloat { self == .corner ? 22 : layout.barHeight - 2 * PaneMetrics.inset }
    var wordInset: CGFloat { self == .corner ? TranscriptStyle.panel.inset : edge }
    /// Where the tabs and the footer start and end.
    var edge: CGFloat { self == .corner ? TranscriptStyle.panel.inset - 2 : 2 * PaneMetrics.inset }
    var footerInset: CGFloat { self == .corner ? 8 : PaneMetrics.inset }
    var footerHeight: CGFloat { PaneMetrics.pillHeight + footerInset }
}

extension TranscriptStyle {
    static let panel = TranscriptStyle(
        text: .body, speaker: .subheadline.weight(.semibold), stamp: CallMetrics.small,
        lineSpacing: 3, speakerGap: 6, stampWidth: 46, stampSpacing: 8, inset: 16)
}
