import AppKit

/// Where the ghost's window goes and how its lines sit, in AppKit screen coordinates.
struct GhostLayout: Equatable {
    /// The width of a ghost whose field reports no frame.
    static let floatingWidth: CGFloat = 480
    private static let maxLines: CGFloat = 6

    let frame: CGRect
    let isRightToLeft: Bool
    /// From the edge that lines start at: the right one when `isRightToLeft`.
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

    private static func screen(
        for caret: CGRect,
        primaryScreenHeight: CGFloat,
        in screens: [CGRect]
    ) -> CGRect? {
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
        isRightToLeft: Bool = false,
        primaryScreenHeight: CGFloat,
        screens: [CGRect] = [],
        ascender: CGFloat,
        descender: CGFloat
    ) {
        guard Self.isValidCaret(caret),
            primaryScreenHeight.isFinite,
            ascender.isFinite, descender.isFinite
        else { return nil }
        self.isRightToLeft = isRightToLeft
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
            let rawIndent: CGFloat
            if isRightToLeft {
                let right = max(field.maxX, caret.origin.x)
                width = right - left
                rawIndent = right - caret.origin.x
            } else {
                width = field.maxX - left
                rawIndent = max(0, caret.origin.x - left)
            }
            // NSStringDrawing stops wrapping onto line 2 when firstLineHeadIndent >= width.
            firstLineIndent = width >= 1 ? min(rawIndent, width - 1) : 0
            let fieldAvailable = field.maxY - caret.origin.y
            available = screenAvailable.map { min(fieldAvailable, $0) } ?? fieldAvailable
        } else {
            firstLineIndent = 0
            let room = activeScreen.map {
                isRightToLeft ? caret.origin.x - $0.minX : $0.maxX - caret.origin.x
            }
            if let room, room > 0 {
                width = min(Self.floatingWidth, max(lineHeight, room))
            } else {
                width = Self.floatingWidth
            }
            left = isRightToLeft ? caret.origin.x - width : caret.origin.x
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
    private static let ink: CGFloat = 0.4
    private static let caretToFontSize = 0.83
    private static let closingPunctuation: Set<Character> = [
        ".", ",", "!", "?", ":", ";", ")", "]", "}", "%", "”", "'", "’", "،", "؛", "؟", "»",
    ]

    let layout: GhostLayout
    private let font: NSFont
    private let firstParagraph: NSParagraphStyle
    private let followingParagraph: NSParagraphStyle

    init?(placement: Aria_Daemon_V1_Placement, screens: [CGRect], isNotes: Bool, isRightToLeft: Bool = false) {
        func rect(_ value: Aria_Daemon_V1_Rect) -> CGRect {
            CGRect(x: value.x, y: value.y, width: value.width, height: value.height)
        }
        var caret = rect(placement.caret)
        guard let primary = screens.first, GhostLayout.isValidCaret(caret) else { return nil }
        let field = placement.hasField ? rect(placement.field) : nil
        // Many fields show an empty line's caret at the left, then start the line at the right.
        if isRightToLeft, placement.lineStart != .right, let field, abs(caret.minX - field.minX) < 0.5 {
            caret.origin.x = field.maxX
        }
        let font: NSFont
        if placement.fontSize.isFinite, placement.fontSize > 0,
            let reported = NSFont(name: placement.fontName, size: placement.fontSize)
        {
            if isNotes, reported.fontName == NSFont.systemFont(ofSize: reported.pointSize).fontName {
                font = Self.notesFont(reported)
                // Notes can add space above an empty line without moving the caret's bottom edge.
                let height = NSLayoutManager().defaultLineHeight(for: font)
                let extra = caret.height - height
                if extra > 0, extra <= 1 {
                    caret.origin.y += extra
                    caret.size.height = height
                }
            } else {
                font = reported
            }
        } else {
            font = .systemFont(ofSize: caret.height * Self.caretToFontSize)
        }
        guard
            let layout = GhostLayout(
                caret: caret,
                field: field,
                isRightToLeft: isRightToLeft,
                primaryScreenHeight: primary.height,
                screens: screens,
                ascender: font.ascender,
                descender: font.descender
            )
        else { return nil }
        self.init(font: font, layout: layout)
    }

    private static func notesFont(_ font: NSFont) -> NSFont {
        // Accessibility doesn't report the wider “a” that Notes uses.
        let alternate: [NSFontDescriptor.FeatureKey: Any] = [
            .init(rawValue: kCTFontOpenTypeFeatureTag as String): "ss07",
            .init(rawValue: kCTFontOpenTypeFeatureValue as String): 1,
        ]
        let descriptor = font.fontDescriptor.addingAttributes([.featureSettings: [alternate]])
        return NSFont(descriptor: descriptor, size: font.pointSize) ?? font
    }

    init(font: NSFont, layout: GhostLayout) {
        self.font = font
        self.layout = layout
        firstParagraph = Self.paragraphStyle(for: layout, firstLineIndent: layout.firstLineIndent)
        followingParagraph = Self.paragraphStyle(for: layout, firstLineIndent: 0)
    }

    private static func paragraphStyle(for layout: GhostLayout, firstLineIndent: CGFloat) -> NSParagraphStyle {
        let style = NSMutableParagraphStyle()
        // Head indents count from the side the line starts on. Left natural, the words would choose it.
        style.baseWritingDirection = layout.isRightToLeft ? .rightToLeft : .leftToRight
        style.alignment = layout.isRightToLeft ? .right : .left
        style.firstLineHeadIndent = firstLineIndent
        style.minimumLineHeight = layout.lineHeight
        style.maximumLineHeight = layout.lineHeight
        style.lineBreakMode = .byWordWrapping
        return style
    }

    func advance(of text: String) -> CGFloat {
        let unadjusted = NSAttributedString(string: text, attributes: [.font: font])
        return CTLineGetTypographicBounds(CTLineCreateWithAttributedString(unadjusted), nil, nil, nil)
    }

    func attributedString(for runs: [GhostState.InkRun], tracking: CGFloat = 0) -> NSAttributedString {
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
            !first.isWhitespace,
            !Self.closingPunctuation.contains(first)
        {
            append("\u{200B}", color: .clear, paragraph: firstParagraph)
        }
        let textStart = content.length
        var inFirstParagraph = true
        for run in runs where !run.text.isEmpty {
            let color = NSColor.labelColor.withAlphaComponent(Self.ink * run.ink)
            if inFirstParagraph, let split = run.text.firstIndex(where: \.isNewline) {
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
        // Tracking would pull joined Arabic letters apart.
        if tracking != 0, !layout.isRightToLeft, content.length > textStart {
            content.addAttribute(
                .tracking, value: tracking, range: NSRange(location: textStart, length: content.length - textStart))
        }
        return content
    }
}
