import AppKit

class MarkdownBlock: NSTextBlock {
    private let color: NSColor

    init(color: NSColor, top: CGFloat, indent: CGFloat) {
        self.color = color
        super.init()
        setContentWidth(100, type: .percentage)
        setWidth(top, type: .absolute, for: .margin, edge: .minY)
        setWidth(indent, type: .absolute, for: .margin, edge: .minX)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    /// AppKit's bounds for a block include its margins.
    func shape(in bounds: NSRect) -> NSRect {
        let left = width(for: .margin, edge: .minX)
        let top = width(for: .margin, edge: .minY)
        return NSRect(
            x: bounds.minX + left, y: bounds.minY + top, width: bounds.width - left, height: bounds.height - top)
    }

    func draw(_ shape: NSRect) {}

    override func drawBackground(
        withFrame frame: NSRect, in view: NSView?, characterRange: NSRange, layoutManager: NSLayoutManager
    ) {
        guard let context = NSGraphicsContext.current else { return }
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        // AppKit turns this off for backgrounds, which leaves curves jagged.
        context.shouldAntialias = true
        color.set()
        let pixels = NSIntegralRectWithOptions(
            context.cgContext.convertToDeviceSpace(shape(in: frame)), .alignAllEdgesNearest)
        draw(context.cgContext.convertToUserSpace(pixels))
    }
}

final class CodeCard: MarkdownBlock {
    static let padding: CGFloat = 12
    static let labelBarHeight: CGFloat = 30
    static let buttonSide: CGFloat = 24
    static let tallestPadding = labelBarHeight + padding

    let language: String?
    let code: String

    init(code: String, language: String?, color: NSColor, top: CGFloat, indent: CGFloat) {
        self.code = code
        self.language = language
        super.init(color: color, top: top, indent: indent)
        setWidth(Self.padding, type: .absolute, for: .padding)
        if language == nil {
            // Without a label, the button shares the first line.
            setWidth(Self.padding + Self.buttonSide, type: .absolute, for: .padding, edge: .maxX)
        } else {
            setWidth(Self.labelBarHeight, type: .absolute, for: .padding, edge: .minY)
        }
    }

    override func draw(_ shape: NSRect) {
        // A filled card would look like a question's bubble.
        let radius = PaneMetrics.innerRadius - 0.5
        NSBezierPath(roundedRect: shape.insetBy(dx: 0.5, dy: 0.5), xRadius: radius, yRadius: radius).stroke()
    }
}

final class QuoteBar: MarkdownBlock {
    private static let width: CGFloat = 3

    override init(color: NSColor, top: CGFloat, indent: CGFloat) {
        super.init(color: color, top: top, indent: indent)
        setWidth(Self.width + 10, type: .absolute, for: .padding, edge: .minX)
    }

    override func draw(_ shape: NSRect) {
        let bar = NSRect(x: shape.minX, y: shape.minY, width: Self.width, height: shape.height)
        NSBezierPath(roundedRect: bar, xRadius: Self.width / 2, yRadius: Self.width / 2).fill()
    }
}

final class MarkdownRule: MarkdownBlock {
    override func draw(_ shape: NSRect) {
        NSRect(x: shape.minX, y: shape.midY.rounded(.down), width: shape.width, height: 1).fill()
    }
}
