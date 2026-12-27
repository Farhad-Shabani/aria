import AppKit

final class MarkdownLayoutManager: NSLayoutManager {
    // The chip must match the space the formatter reserves with kerning.
    static let chipPadding: CGFloat = 3
    private static let radius: CGFloat = 4

    @MainActor func layOut(_ container: NSTextContainer) {
        ensureLayout(for: container)
        container.textView?.needsDisplay = true
    }

    // AppKit can redraw the whole card for every line. `layOut` requests one redraw instead.
    override func invalidateDisplay(forCharacterRange range: NSRange) {
        if firstUnlaidCharacterIndex() >= textStorage?.length ?? 0 { super.invalidateDisplay(forCharacterRange: range) }
    }

    override func fillBackgroundRectArray(
        _ rects: UnsafePointer<NSRect>, count: Int, forCharacterRange range: NSRange, color: NSColor
    ) {
        // AppKit also draws selections and table borders here. Borders can match the chip color.
        guard let textStorage, range.location < textStorage.length,
            textStorage.attribute(.backgroundColor, at: range.location, effectiveRange: nil) as? NSColor == color,
            let font = textStorage.attribute(.font, at: range.location, effectiveRange: nil) as? NSFont,
            count > 0, rects[0].height > font.xHeight
        else {
            super.fillBackgroundRectArray(rects, count: count, forCharacterRange: range, color: color)
            return
        }
        NSGraphicsContext.saveGraphicsState()
        defer { NSGraphicsContext.restoreGraphicsState() }
        NSGraphicsContext.current?.shouldAntialias = true
        let height = (font.ascender - font.descender).rounded(.up) + 2
        for rect in UnsafeBufferPointer(start: rects, count: count) {
            let chip = NSRect(
                x: rect.minX - Self.chipPadding, y: rect.minY, width: rect.width + Self.chipPadding,
                height: min(height, rect.height))
            NSBezierPath(roundedRect: chip, xRadius: Self.radius, yRadius: Self.radius).fill()
        }
    }
}
