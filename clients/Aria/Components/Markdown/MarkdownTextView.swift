import AppKit

class MarkdownTextView: NSTextView {
    var copyCode: (String) -> Void = { _ in }

    private let storage = NSTextStorage()
    // TextKit 2 falls back to TextKit 1 for tables.
    private let manager = MarkdownLayoutManager()
    private var source: String?
    private var style: MarkdownStyle?
    private var fitted: (width: CGFloat, height: CGFloat)?
    private var bars: [(view: CodeCardBar, range: NSRange)] = []
    private var barsWidth: CGFloat?

    init() {
        let container = NSTextContainer(size: NSSize(width: 0, height: CGFloat.greatestFiniteMagnitude))
        container.lineFragmentPadding = MarkdownLayoutManager.chipPadding
        manager.addTextContainer(container)
        storage.addLayoutManager(manager)
        super.init(frame: .zero, textContainer: container)
        isEditable = false
        isSelectable = true
        drawsBackground = false
        linkTextAttributes = [.foregroundColor: NSColor.controlAccentColor, .cursor: NSCursor.pointingHand]
        textContainerInset = .zero
        isVerticallyResizable = false
        isHorizontallyResizable = false
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    func show(_ source: String, style: MarkdownStyle) {
        guard source != self.source || style != self.style else { return }
        let selection = source == self.source ? selectedRange() : NSRange(location: 0, length: 0)
        self.source = source
        self.style = style
        fitted = nil
        storage.setAttributedString(MarkdownFormatter.format(source, style: style))
        setSelectedRange(selection)
        rebuildBars(style: style)
        invalidateIntrinsicContentSize()
        needsLayout = true
    }

    func height(for width: CGFloat) -> CGFloat {
        if let fitted, fitted.width == width { return fitted.height }
        guard let textContainer else { return 0 }
        textContainer.size.width = width
        manager.layOut(textContainer)
        let height = manager.usedRect(for: textContainer).height.rounded(.up)
        fitted = (width, height)
        return height
    }

    override func layout() {
        super.layout()
        // SwiftUI can measure other widths after the one it settles on.
        if textContainer?.size.width != bounds.width { textContainer?.size.width = bounds.width }
        placeBars()
    }

    // AppKit skips a block when a scroll strip touches only its padding.
    override func draw(_ dirtyRect: NSRect) {
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        dirtyRect.clip()
        super.draw(dirtyRect.insetBy(dx: 0, dy: -CodeCard.tallestPadding))
    }

    // This override keeps AppKit tracking the drag until the selection is final.
    override func mouseDown(with event: NSEvent) { super.mouseDown(with: event) }

    // Rich text can paste pale letters onto a white page.
    override var writablePasteboardTypes: [NSPasteboard.PasteboardType] { [.concealed, .string] }

    override func writeSelection(to pasteboard: NSPasteboard, type: NSPasteboard.PasteboardType) -> Bool {
        if type == .concealed { return pasteboard.setString("", forType: type) }
        guard type == .string else { return false }
        let selected = (string as NSString).substring(with: selectedRange())
        return pasteboard.setString(
            selected.replacingOccurrences(of: MarkdownFormatter.lineSeparator, with: "\n"), forType: .string)
    }

    // Creating a button for every card can freeze replies with thousands of cards.
    private static let mostBars = 200

    private func rebuildBars(style: MarkdownStyle) {
        for bar in bars { bar.view.removeFromSuperview() }
        bars.removeAll(keepingCapacity: true)
        barsWidth = nil
        storage.enumerateAttribute(.paragraphStyle, in: NSRange(location: 0, length: storage.length)) {
            value, range, stop in
            guard let card = (value as? NSParagraphStyle)?.textBlocks.last as? CodeCard else { return }
            // One card can span several paragraph styles.
            if let last = bars.last, last.view.card === card {
                bars[bars.count - 1].range.formUnion(range)
                return
            }
            guard bars.count < Self.mostBars else {
                stop.pointee = true
                return
            }
            let bar = CodeCardBar(card: card, style: style) { [weak self] in self?.copyCode(card.code) }
            bars.append((bar, range))
            addSubview(bar)
        }
    }

    private func placeBars() {
        guard !bars.isEmpty, barsWidth != bounds.width, let textContainer, let style else { return }
        barsWidth = bounds.width
        // A block has no bounds until its text is laid out.
        manager.layOut(textContainer)
        let firstLineHeight = manager.defaultLineHeight(for: style.code) + 2 * CodeCard.padding
        for (view, range) in bars {
            let glyphs = manager.glyphRange(forCharacterRange: range, actualCharacterRange: nil)
            let shape = view.card.shape(in: manager.boundsRect(for: view.card, glyphRange: glyphs))
            let height = view.card.language == nil ? firstLineHeight : CodeCard.labelBarHeight
            view.frame = NSRect(x: shape.minX, y: shape.minY, width: shape.width, height: height)
        }
    }
}
