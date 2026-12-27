import AppKit
import SwiftUI

@MainActor
final class PalettePanel {
    static let size = NSSize(width: 760, height: 480)
    /// How far above the screen's middle the panel sits, as a share of the space above it when
    /// centered, as Spotlight does.
    private static let lift: CGFloat = 0.35
    private static let settleDuration: TimeInterval = 0.26
    private static let settleRise: CGFloat = 6

    private let panel: KeyPanel
    private let shadow = PaletteShadow()
    private let surface = NSView(frame: NSRect(origin: .zero, size: PalettePanel.size))
    private let panes = PalettePanesView()
    private let host = NSHostingView(rootView: AnyView(EmptyView()))
    private var content = AnyView(EmptyView())

    /// - Parameters:
    ///   - resignedKey: Called when clicking elsewhere takes the keys away,
    ///     but not when a sheet does.
    ///   - pressed: Every key, before the view in focus sees it, unless an
    ///     input method is composing. Returns whether it was taken.
    ///   - followsPointer: `true` on a pointer move and `false` on a key press or a left or
    ///     right click, before the views see the event.
    init(
        resignedKey: @escaping @MainActor () -> Void,
        pressed: @escaping @MainActor (NSEvent) -> Bool,
        followsPointer: @escaping @MainActor (Bool) -> Void
    ) {
        panel = KeyPanel(resignedKey: resignedKey, pressed: pressed, followsPointer: followsPointer)
        configure()
        NSWorkspace.shared.notificationCenter.addObserver(
            forName: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                if let self, self.isVisible { self.render() }
            }
        }
    }

    var isVisible: Bool { panel.isVisible }

    var isEditingField: Bool {
        panel.isKeyWindow && (panel.firstResponder as? NSText)?.delegate is FocusingTextField
    }

    func returnKeysToField() { panel.returnKeysToField() }

    func show(_ content: some View) {
        self.content = AnyView(content)
        render()
        position()
        // Dictation targets the active app, not just the window receiving keys.
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
        settle()
    }

    private func render() {
        panes.ground = .current
        host.rootView = AnyView(content.paletteGround(panes.ground))
    }

    private func settle() {
        guard panes.ground == .glass, !NSWorkspace.shared.accessibilityDisplayShouldReduceMotion else { return }
        for case let view? in [surface, shadow.contentView] {
            view.layer?.add(entrance(of: view), forKey: "settle")
        }
    }

    private func entrance(of view: NSView) -> CAAnimation {
        let middle = CGPoint(x: view.bounds.midX, y: view.bounds.midY)
        let rise = CABasicAnimation(keyPath: "sublayerTransform")
        var start = CATransform3DMakeTranslation(middle.x, middle.y - Self.settleRise, 0)
        start = CATransform3DScale(start, 0.975, 0.975, 1)
        rise.fromValue = CATransform3DTranslate(start, -middle.x, -middle.y, 0)
        let appear = CABasicAnimation(keyPath: "opacity")
        appear.fromValue = 0
        let entrance = CAAnimationGroup()
        entrance.animations = [rise, appear]
        entrance.duration = Self.settleDuration
        entrance.timingFunction = CAMediaTimingFunction(controlPoints: 0.2, 0.9, 0.25, 1)
        return entrance
    }

    /// Shows an open or save panel as a sheet, so the palette stays open while the user chooses.
    /// `nil` when they cancel.
    func choose(_ savePanel: NSSavePanel) async -> URL? {
        guard await savePanel.beginSheetModal(for: panel) == .OK else { return nil }
        return savePanel.url
    }

    func hide(returningTo application: NSRunningApplication?) {
        let hadFocus = panel.isKeyWindow
        panel.orderOut(nil)
        content = AnyView(EmptyView())
        host.rootView = content
        if hadFocus { application?.activate() }
    }

    private func configure() {
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.level = .floating
        shadow.level = panel.level
        panel.isMovableByWindowBackground = false
        panel.hidesOnDeactivate = false
        panel.acceptsMouseMovedEvents = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        shadow.collectionBehavior = panel.collectionBehavior.union(.ignoresCycle)
        // Transparent gaps can pass clicks to the window behind the panel.
        panel.ignoresMouseEvents = false

        surface.wantsLayer = true
        host.sizingOptions = []
        for view in [panes, host] {
            view.frame = surface.bounds
            view.autoresizingMask = [.width, .height]
            surface.addSubview(view)
        }
        panel.contentView = surface
        panel.addChildWindow(shadow, ordered: .below)
    }

    var hasSelection: Bool { panel.hasSelection }

    private func position() {
        guard let screen = NSScreen.main else { return }
        let frame = screen.visibleFrame
        let spare = frame.height - Self.size.height
        let origin = NSPoint(
            x: frame.midX - Self.size.width / 2,
            y: frame.minY + spare / 2 + spare * Self.lift / 2
        )
        panel.setFrame(NSRect(origin: origin, size: Self.size), display: true)
        shadow.follow(panel.frame)
    }
}

/// A borderless panel refuses keys unless told otherwise.
private final class KeyPanel: NSPanel {
    private let resignedKey: @MainActor () -> Void
    private let pressed: @MainActor (NSEvent) -> Bool
    private let followsPointer: @MainActor (Bool) -> Void

    init(
        resignedKey: @escaping @MainActor () -> Void,
        pressed: @escaping @MainActor (NSEvent) -> Bool,
        followsPointer: @escaping @MainActor (Bool) -> Void
    ) {
        self.resignedKey = resignedKey
        self.pressed = pressed
        self.followsPointer = followsPointer
        super.init(
            contentRect: NSRect(origin: .zero, size: PalettePanel.size),
            styleMask: [.borderless],
            backing: .buffered,
            defer: false
        )
    }

    /// Keys reach the palette before a text field's editor, which would
    /// otherwise take ⌃N, ⌃P and Esc. A key composing text in an input
    /// method stays with it.
    override func sendEvent(_ event: NSEvent) {
        switch event.type {
        case .mouseMoved: followsPointer(true)
        case .keyDown, .leftMouseDown, .rightMouseDown: followsPointer(false)
        default: break
        }
        if event.type == .keyDown, !isComposing {
            if pressed(event) { return }
            if Self.edits(event) { returnKeysToField() }
            if let action = Self.editAction(for: event), NSApp.sendAction(action, to: nil, from: self) { return }
        }
        super.sendEvent(event)
        if [.leftMouseDown, .keyDown].contains(event.type), pageText?.selectedRange().length == 0 {
            returnKeysToField()
        }
    }

    func returnKeysToField() {
        guard pageText != nil, let field = contentView?.focusingField, field.isEnabled else { return }
        field.takeFocus()
    }

    private static func edits(_ event: NSEvent) -> Bool {
        let modifiers = event.modifierFlags.intersection(PaletteKey.chordModifiers)
        if modifiers == .command {
            return ["v", "\u{7F}"].contains(event.charactersIgnoringModifiers?.lowercased())
        }
        guard modifiers.isDisjoint(with: [.command, .control]) else { return false }
        // A dead key such as ⌥E starts an accent without producing text.
        guard let first = event.characters?.unicodeScalars.first else { return true }
        // AppKit gives arrows and other function keys private-use characters.
        return !(0xF700...0xF8FF).contains(first.value)
    }

    // A menu bar app may have no Edit menu to handle these shortcuts.
    private static func editAction(for event: NSEvent) -> Selector? {
        guard event.modifierFlags.intersection(PaletteKey.chordModifiers) == .command else { return nil }
        return switch event.charactersIgnoringModifiers?.lowercased() {
        case "c": #selector(NSText.copy(_:))
        case "v": #selector(NSText.paste(_:))
        case "x": #selector(NSText.cut(_:))
        case "a": #selector(NSResponder.selectAll(_:))
        default: nil
        }
    }

    var hasSelection: Bool {
        let copy = #selector(NSText.copy(_:))
        guard let target = NSApp.target(forAction: copy, to: nil, from: self) else { return false }
        guard let validator = target as? NSUserInterfaceValidations else { return true }
        return validator.validateUserInterfaceItem(NSMenuItem(title: "", action: copy, keyEquivalent: ""))
    }

    private var isComposing: Bool {
        (firstResponder as? NSTextView)?.hasMarkedText() ?? false
    }

    override var canBecomeKey: Bool { true }

    /// A sheet takes the keys from the panel without closing the palette.
    override func resignKey() {
        super.resignKey()
        guard attachedSheet == nil else { return }
        resignedKey()
    }
}

extension NSView {
    fileprivate var focusingField: FocusingTextField? {
        (self as? FocusingTextField) ?? subviews.lazy.compactMap(\.focusingField).first
    }
}
