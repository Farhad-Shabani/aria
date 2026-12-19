import AppKit

enum CaretCoordinates {
    // Both systems use the primary screen even when the caret is on another display.
    // Accessibility measures from the top left, AppKit from the bottom left.
    static func appKitBottom(accessibilityTop: CGFloat, height: CGFloat, primaryScreenHeight: CGFloat) -> CGFloat {
        primaryScreenHeight - accessibilityTop - height
    }
}

final class CaretPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }

    convenience init(content: NSView) {
        self.init(
            contentRect: .zero,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        isOpaque = false
        backgroundColor = .clear
        hasShadow = false
        hidesOnDeactivate = false
        ignoresMouseEvents = true
        level = .statusBar
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient, .ignoresCycle]
        animationBehavior = .none
        // Screen readers should announce only the field underneath.
        setAccessibilityElement(false)
        contentView = content
    }
}
