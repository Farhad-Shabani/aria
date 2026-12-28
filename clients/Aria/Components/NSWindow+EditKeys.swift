import AppKit

/// A menu bar app may have no Edit menu to handle these shortcuts, so a panel that takes keys does.
extension NSWindow {
    /// Returns whether the view in focus took it.
    func takesEditKey(_ event: NSEvent) -> Bool {
        guard let action = Self.editAction(for: event) else { return false }
        return firstResponder?.tryToPerform(action, with: self) ?? false
    }

    /// Whether ⌘C has something to copy where the focus is.
    var hasSelection: Bool {
        let copy = #selector(NSText.copy(_:))
        var responder = firstResponder
        while let candidate = responder, !candidate.responds(to: copy) { responder = candidate.nextResponder }
        guard let responder else { return false }
        guard let validator = responder as? NSUserInterfaceValidations else { return true }
        return validator.validateUserInterfaceItem(NSMenuItem(title: "", action: copy, keyEquivalent: ""))
    }

    /// An input method composes text, so the keys belong to it.
    var isComposing: Bool { (firstResponder as? NSTextView)?.hasMarkedText() ?? false }

    private static func editAction(for event: NSEvent) -> Selector? {
        guard event.modifierFlags.intersection(PanelKey.chordModifiers) == .command else { return nil }
        return switch event.charactersIgnoringModifiers?.lowercased() {
        case "c": #selector(NSText.copy(_:))
        case "v": #selector(NSText.paste(_:))
        case "x": #selector(NSText.cut(_:))
        case "a": #selector(NSResponder.selectAll(_:))
        default: nil
        }
    }
}
