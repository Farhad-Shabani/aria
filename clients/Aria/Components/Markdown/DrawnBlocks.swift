import AppKit

class DrawnBlock: NSTextBlock {
    private let color: NSColor

    init(color: NSColor, top: CGFloat, indent: CGFloat) {
        self.color = color
        super.init()
        setContentWidth(100, type: .percentageValueType)
        setWidth(top, type: .absoluteValueType, for: .margin, edge: .minY)
        setWidth(indent, type: .absoluteValueType, for: .margin, edge: .minX)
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

final class QuoteBar: DrawnBlock {
    private static let width: CGFloat = 3

    override init(color: NSColor, top: CGFloat, indent: CGFloat) {
        super.init(color: color, top: top, indent: indent)
        setWidth(Self.width + 10, type: .absoluteValueType, for: .padding, edge: .minX)
    }

    override func draw(_ shape: NSRect) {
        let bar = NSRect(x: shape.minX, y: shape.minY, width: Self.width, height: shape.height)
        NSBezierPath(roundedRect: bar, xRadius: Self.width / 2, yRadius: Self.width / 2).fill()
    }
}

final class MarkdownRule: DrawnBlock {
    override func draw(_ shape: NSRect) {
        NSRect(x: shape.minX, y: shape.midY.rounded(.down), width: shape.width, height: 1).fill()
    }
}
