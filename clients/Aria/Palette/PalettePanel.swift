import AppKit
import SwiftUI

@MainActor
final class PalettePanel {
    static let size = NSSize(width: 760, height: 480)
    private static let cornerRadius: CGFloat = 14
    /// How far above the screen's middle the panel sits, as a share of the space above it when
    /// centered, as Spotlight does.
    private static let lift: CGFloat = 0.35
    /// The brand's night laid over the blur, so the palette reads darker than
    /// the material alone.
    private static let tint = NSColor(BrandColor.deep.color.opacity(0.6))
    private static let edge = NSColor(BrandColor.hairline)

    private let panel: KeyPanel
    private let host = NSHostingView(rootView: AnyView(EmptyView()))
    private weak var dictationField: FocusingTextField? {
        didSet {
            oldValue?.isDictating = false
            dictationField?.isDictating = true
        }
    }

    /// - Parameters:
    ///   - resignedKey: Called when clicking elsewhere takes the keys away,
    ///     but not when a sheet does.
    ///   - pressed: Every key, before the view in focus sees it, unless an
    ///     input method is composing. Returns whether it was taken.
    ///   - followsPointer: `true` on a pointer move and `false` on a key press or a left or
    ///     right click, before the views see the event.
    init(
        events: DaemonEvents,
        resignedKey: @escaping @MainActor () -> Void,
        pressed: @escaping @MainActor (NSEvent) -> Bool,
        followsPointer: @escaping @MainActor (Bool) -> Void
    ) {
        panel = KeyPanel(resignedKey: resignedKey, pressed: pressed, followsPointer: followsPointer)
        configure()
        events.onDictation { [weak self] event in self?.apply(event) }
    }

    func apply(_ event: Aria_Daemon_V1_DictationEvent?) {
        switch event?.stage {
        case .recording:
            let editor = panel.firstResponder as? NSTextView
            dictationField =
                event?.route == .deliver && panel.isKeyWindow ? editor?.delegate as? FocusingTextField : nil
        case .delivered, .failed, .cancelled, nil:
            dictationField = nil
        default:
            break
        }
    }

    var isVisible: Bool { panel.isVisible }

    func show(_ content: some View) {
        host.rootView = AnyView(content)
        position()
        // Dictation targets the active app, not just the window receiving keys.
        NSApp.activate(ignoringOtherApps: true)
        panel.makeKeyAndOrderFront(nil)
    }

    /// Shows an open or save panel as a sheet, so the palette stays open while the user chooses.
    /// `nil` when they cancel.
    func choose(_ savePanel: NSSavePanel) async -> URL? {
        guard await savePanel.beginSheetModal(for: panel) == .OK else { return nil }
        return savePanel.url
    }

    func hide(returningTo application: NSRunningApplication?) {
        let hadFocus = panel.isKeyWindow
        dictationField = nil
        panel.orderOut(nil)
        host.rootView = AnyView(EmptyView())
        if hadFocus { application?.activate() }
    }

    private func configure() {
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = true
        panel.level = .floating
        panel.isMovableByWindowBackground = false
        panel.hidesOnDeactivate = false
        panel.acceptsMouseMovedEvents = true
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient]
        // The tint keeps the glass dark in either mode, so the text must be light.
        panel.appearance = NSAppearance(named: .darkAqua)

        let blur = NSVisualEffectView(frame: NSRect(origin: .zero, size: Self.size))
        blur.material = .hudWindow
        blur.blendingMode = .behindWindow
        blur.state = .active
        blur.wantsLayer = true
        blur.layer?.cornerRadius = Self.cornerRadius
        blur.layer?.masksToBounds = true
        blur.layer?.borderWidth = 1
        blur.layer?.borderColor = Self.edge.cgColor

        let dim = NSView(frame: blur.bounds)
        dim.wantsLayer = true
        dim.layer?.backgroundColor = Self.tint.cgColor
        dim.autoresizingMask = [.width, .height]
        blur.addSubview(dim)

        host.sizingOptions = []
        host.frame = blur.bounds
        host.autoresizingMask = [.width, .height]
        blur.addSubview(host)
        panel.contentView = blur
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
            if let action = Self.editAction(for: event), NSApp.sendAction(action, to: nil, from: self) { return }
        }
        super.sendEvent(event)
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
