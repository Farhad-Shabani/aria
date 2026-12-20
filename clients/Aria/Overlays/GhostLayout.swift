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

    static func isValidCaret(_ rect: CGRect) -> Bool {
        rect.origin.x.isFinite && rect.origin.y.isFinite
            && rect.size.width.isFinite && rect.size.width >= 0
            && rect.size.height.isFinite && rect.size.height > 0
    }

    static func screen(
        for caret: CGRect,
        primaryScreenHeight: CGFloat,
        in screens: [CGRect]
    ) -> CGRect? {
        guard isValidCaret(caret), primaryScreenHeight.isFinite else { return nil }
        let caretBottom = CaretCoordinates.appKitBottom(
            accessibilityTop: caret.origin.y,
            height: caret.size.height,
            primaryScreenHeight: primaryScreenHeight
        )
        return screens.first { $0.contains(CGPoint(x: caret.origin.x, y: caretBottom)) }
    }

    private static func validField(_ rect: CGRect?) -> CGRect? {
        guard let rect,
            rect.origin.x.isFinite, rect.origin.y.isFinite,
            rect.size.width.isFinite, rect.size.width > 0,
            rect.size.height.isFinite, rect.size.height > 0
        else { return nil }
        return rect
    }

    init?(
        caret: CGRect,
        field: CGRect?,
        primaryScreenHeight: CGFloat,
        screens: [CGRect] = [],
        ascender: CGFloat,
        descender: CGFloat
    ) {
        guard Self.isValidCaret(caret),
            primaryScreenHeight.isFinite,
            ascender.isFinite, descender.isFinite
        else { return nil }
        lineHeight = caret.size.height
        baselineOffset = (caret.size.height - ascender - abs(descender)) / 2
        let activeScreen = Self.screen(
            for: caret, primaryScreenHeight: primaryScreenHeight, in: screens)
        let caretTopAppKit = CaretCoordinates.appKitBottom(
            accessibilityTop: caret.origin.y, height: 0, primaryScreenHeight: primaryScreenHeight)
        let screenAvailable = activeScreen.map { caretTopAppKit - $0.minY }
        let left: CGFloat
        let width: CGFloat
        let available: CGFloat
        if let field = Self.validField(field) {
            left = min(field.origin.x, caret.origin.x)
            width = field.maxX - left
            let rawIndent = max(0, caret.origin.x - left)
            // NSStringDrawing stops wrapping onto line 2 when firstLineHeadIndent >= width.
            firstLineIndent = width >= 1 ? min(rawIndent, width - 1) : 0
            let fieldAvailable = field.maxY - caret.origin.y
            available = screenAvailable.map { min(fieldAvailable, $0) } ?? fieldAvailable
        } else {
            left = caret.origin.x
            firstLineIndent = 0
            if let activeScreen, activeScreen.maxX > left {
                width = min(Self.floatingWidth, max(lineHeight, activeScreen.maxX - left))
            } else {
                width = Self.floatingWidth
            }
            available = screenAvailable ?? (lineHeight * Self.maxLines)
        }
        let lines = Int(max(1, min(Self.maxLines, floor(available / lineHeight))))
        lineCount = lines
        let height = CGFloat(lines) * lineHeight
        frame = CGRect(
            x: left,
            y: CaretCoordinates.appKitBottom(
                accessibilityTop: caret.origin.y, height: height, primaryScreenHeight: primaryScreenHeight),
            width: width,
            height: height
        )
    }
}

struct GhostText {
    private static let closingPunctuation: Set<Character> = [
        ".", ",", "!", "?", ":", ";", ")", "]", "}", "%", "”", "'", "’",
    ]
    private static let lineBreaks: Set<Character> = ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"]

    let font: NSFont
    let layout: GhostLayout
    let ink: CGFloat
    private let firstParagraph: NSParagraphStyle
    private let followingParagraph: NSParagraphStyle

    init(font: NSFont, layout: GhostLayout, ink: CGFloat) {
        self.font = font
        self.layout = layout
        self.ink = ink
        firstParagraph = Self.paragraphStyle(
            lineHeight: layout.lineHeight, firstLineIndent: layout.firstLineIndent)
        followingParagraph = Self.paragraphStyle(lineHeight: layout.lineHeight, firstLineIndent: 0)
    }

    private static func paragraphStyle(lineHeight: CGFloat, firstLineIndent: CGFloat) -> NSParagraphStyle {
        let style = NSMutableParagraphStyle()
        style.firstLineHeadIndent = firstLineIndent
        style.minimumLineHeight = lineHeight
        style.maximumLineHeight = lineHeight
        style.lineBreakMode = .byWordWrapping
        return style
    }

    func attributedString(for runs: [GhostState.InkRun]) -> NSAttributedString {
        let content = NSMutableAttributedString()
        func append(_ string: String, color: NSColor, paragraph: NSParagraphStyle) {
            content.append(
                NSAttributedString(
                    string: string,
                    attributes: [
                        .font: font,
                        .foregroundColor: color,
                        .paragraphStyle: paragraph,
                        .baselineOffset: layout.baselineOffset,
                    ]
                ))
        }
        // Without a leading break opportunity, TextKit splits or drops the first
        // word when `firstLineHeadIndent` leaves too little room on line 1.
        if layout.firstLineIndent > 0, layout.lineCount > 1,
            let first = runs.first(where: { !$0.text.isEmpty })?.text.first,
            !first.isWhitespace, !first.isNewline,
            !Self.closingPunctuation.contains(first)
        {
            append("\u{200B}", color: .clear, paragraph: firstParagraph)
        }
        var inFirstParagraph = true
        for run in runs where !run.text.isEmpty {
            let color = NSColor.labelColor.withAlphaComponent(ink * run.ink)
            if inFirstParagraph, let split = run.text.firstIndex(where: { Self.lineBreaks.contains($0) }) {
                let afterBreak = run.text.index(after: split)
                append(String(run.text[..<afterBreak]), color: color, paragraph: firstParagraph)
                inFirstParagraph = false
                if afterBreak < run.text.endIndex {
                    append(String(run.text[afterBreak...]), color: color, paragraph: followingParagraph)
                }
            } else {
                append(run.text, color: color, paragraph: inFirstParagraph ? firstParagraph : followingParagraph)
            }
        }
        return content
    }
}
