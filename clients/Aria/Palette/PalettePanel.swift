import AppKit
import Combine
import SwiftUI

@MainActor
final class PalettePanel {
    static let size = PaneLayout.palette.size

    private let panel: KeyPanel
    private let shadow = PaneShadow()
    private let surface = NSView(frame: NSRect(origin: .zero, size: PalettePanel.size))
    private let panes = PanesView()
    private let host = NSHostingView(rootView: AnyView(EmptyView()))
    private var content = AnyView(EmptyView())
    private var changes: Set<AnyCancellable> = []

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
        NSWorkspace.shared.notificationCenter
            .publisher(for: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                if let self, isVisible { render() }
            }
            .store(in: &changes)
    }

    var isVisible: Bool { panel.isVisible }

    /// The Settings shortcut can reach the menu without reaching the panel's `sendEvent`.
    func takesMenuKey(_ event: NSEvent) -> Bool { panel.isKeyWindow && panel.takes(event) }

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
        host.rootView = AnyView(content.paneGround(panes.ground))
    }

    private func settle() {
        if panes.ground == .glass { PaneEntrance.settle.play(on: [surface, shadow.contentView]) }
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
        panel.setFrame(PaneLayout.palette.centered(in: screen.visibleFrame), display: true)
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
        if takes(event) { return }
        if event.type == .keyDown, !isComposing {
            if Self.edits(event) { returnKeysToField() }
            if takesEditKey(event) { return }
        }
        super.sendEvent(event)
        if [.leftMouseDown, .keyDown].contains(event.type), pageText?.selectedRange().length == 0 {
            returnKeysToField()
        }
    }

    func takes(_ event: NSEvent) -> Bool {
        event.type == .keyDown && !isComposing && pressed(event)
    }

    func returnKeysToField() {
        guard pageText != nil, let field = contentView?.focusingField, field.isEnabled else { return }
        field.takeFocus()
    }

    private static func edits(_ event: NSEvent) -> Bool {
        let modifiers = event.modifierFlags.intersection(PanelKey.chordModifiers)
        if modifiers == .command {
            return ["v", "\u{7F}"].contains(event.charactersIgnoringModifiers?.lowercased())
        }
        guard modifiers.isDisjoint(with: [.command, .control]) else { return false }
        // A dead key such as ⌥E starts an accent without producing text.
        guard let first = event.characters?.unicodeScalars.first else { return true }
        // AppKit gives arrows and other function keys private-use characters.
        return !(0xF700...0xF8FF).contains(first.value)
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
