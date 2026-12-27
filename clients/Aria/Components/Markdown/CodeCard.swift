import AppKit

final class CodeCard: DrawnBlock {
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
