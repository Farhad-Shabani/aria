import AppKit

/// Where the ghost's window goes and how its lines sit, in AppKit screen coordinates.
struct GhostLayout: Equatable {
    /// The width of a ghost whose field reports no frame.
    static let floatingWidth: CGFloat = 480
    private static let maxLines: CGFloat = 6

    let frame: CGRect
    let firstLineIndent: CGFloat
    let lineHeight: CGFloat
    let lineCount: Int
    /// Lifts each line so its glyphs centre on the caret like the app's own.
    let baselineOffset: CGFloat

    /// Whole-point window frame so `NSPanel.setFrame` never churns on sub-point values.
    var windowFrame: CGRect { frame.integral }

    /// Where `frame` sits inside `windowFrame`, in flipped top-left view coordinates.
    var drawRect: CGRect {
        let window = windowFrame
        return CGRect(
            x: frame.minX - window.minX,
            y: window.maxY - frame.maxY,
            width: frame.width,
            height: frame.height
        )
    }

    init?(
        caret: CGRect,
        field: CGRect?,
        primaryScreenHeight: CGFloat,
        screen: CGRect? = nil,
        ascender: CGFloat,
        descender: CGFloat
    ) {
        guard caret.minX.isFinite, caret.minY.isFinite,
            caret.width.isFinite, caret.width >= 0,
            caret.height.isFinite, caret.height > 0,
            primaryScreenHeight.isFinite,
            ascender.isFinite, descender.isFinite
        else { return nil }
        lineHeight = caret.height
        baselineOffset = (caret.height - ascender - abs(descender)) / 2
        let validField = field.flatMap { rect -> CGRect? in
            guard rect.minX.isFinite, rect.minY.isFinite,
                rect.width.isFinite, rect.width > 0,
                rect.height.isFinite, rect.height > 0
            else { return nil }
            return rect
        }
        let left: CGFloat
        let width: CGFloat
        let lines: Int
        if let field = validField {
            left = min(field.minX, caret.minX)
            width = field.maxX - left
            firstLineIndent = max(0, caret.minX - left)
            let fieldAvailable = field.maxY - caret.minY
            let available =
                screen.map { min(fieldAvailable, (primaryScreenHeight - caret.minY) - $0.minY) }
                ?? fieldAvailable
            lines = Int(max(1, min(Self.maxLines, floor(available / lineHeight))))
        } else {
            left = caret.minX
            firstLineIndent = 0
            if let screen, screen.maxX > left {
                width = min(Self.floatingWidth, max(lineHeight, screen.maxX - left))
                let available = (primaryScreenHeight - caret.minY) - screen.minY
                lines = Int(max(1, min(Self.maxLines, floor(available / lineHeight))))
            } else {
                width = Self.floatingWidth
                lines = Int(Self.maxLines)
            }
        }
        lineCount = lines
        let height = CGFloat(lines) * lineHeight
        frame = CGRect(
            x: left,
            y: CaretCoordinates.appKitBottom(
                accessibilityTop: caret.minY, height: height, primaryScreenHeight: primaryScreenHeight),
            width: width,
            height: height
        )
    }
}

enum GhostText {
    private static let closingPunctuation: Set<Character> = [
        ".", ",", "!", "?", ":", ";", ")", "]", "}", "%", "”", "'", "’",
    ]
    private static let lineBreaks: Set<Character> = ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"]

    static func paragraphStyle(lineHeight: CGFloat, firstLineIndent: CGFloat) -> NSParagraphStyle {
        let style = NSMutableParagraphStyle()
        style.firstLineHeadIndent = firstLineIndent
        style.minimumLineHeight = lineHeight
        style.maximumLineHeight = lineHeight
        style.lineBreakMode = .byWordWrapping
        return style
    }

    static func attributedString(
        runs: [GhostState.InkRun],
        font: NSFont,
        layout: GhostLayout,
        firstParagraph: NSParagraphStyle,
        followingParagraph: NSParagraphStyle,
        ink: CGFloat
    ) -> NSAttributedString {
        let content = NSMutableAttributedString()
        // Without a leading break opportunity, TextKit splits or drops the first
        // word when `firstLineHeadIndent` leaves too little room on line 1.
        if layout.firstLineIndent > 0, layout.lineCount > 1,
            let first = runs.first(where: { !$0.text.isEmpty })?.text.first,
            !first.isWhitespace, !first.isNewline,
            !closingPunctuation.contains(first)
        {
            content.append(
                NSAttributedString(
                    string: "\u{200B}",
                    attributes: [
                        .font: font,
                        .foregroundColor: NSColor.clear,
                        .paragraphStyle: firstParagraph,
                        .baselineOffset: layout.baselineOffset,
                    ]
                ))
        }
        var inFirstParagraph = true
        for run in runs where !run.text.isEmpty {
            let color = NSColor.labelColor.withAlphaComponent(ink * run.ink)
            if inFirstParagraph, let split = run.text.firstIndex(where: { lineBreaks.contains($0) }) {
                let afterBreak = run.text.index(after: split)
                content.append(
                    NSAttributedString(
                        string: String(run.text[..<afterBreak]),
                        attributes: [
                            .font: font,
                            .foregroundColor: color,
                            .paragraphStyle: firstParagraph,
                            .baselineOffset: layout.baselineOffset,
                        ]
                    ))
                inFirstParagraph = false
                if afterBreak < run.text.endIndex {
                    content.append(
                        NSAttributedString(
                            string: String(run.text[afterBreak...]),
                            attributes: [
                                .font: font,
                                .foregroundColor: color,
                                .paragraphStyle: followingParagraph,
                                .baselineOffset: layout.baselineOffset,
                            ]
                        ))
                }
            } else {
                content.append(
                    NSAttributedString(
                        string: run.text,
                        attributes: [
                            .font: font,
                            .foregroundColor: color,
                            .paragraphStyle: inFirstParagraph ? firstParagraph : followingParagraph,
                            .baselineOffset: layout.baselineOffset,
                        ]
                    ))
            }
        }
        return content
    }
}
