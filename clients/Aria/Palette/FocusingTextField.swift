import AppKit
import SwiftUI

/// A borderless one-line field that takes the keys, with its text selected, as soon as it is in a
/// window.
final class FocusingTextField: NSTextField {
    // Ghost text overlaps the placeholder until dictation inserts the first words.
    var hint: String? {
        didSet { if hint != oldValue { refreshHint() } }
    }

    private var isDictating = false {
        didSet { if isDictating != oldValue { refreshHint() } }
    }

    private var hintColor = NSColor.placeholderTextColor {
        didSet { if hintColor != oldValue { refreshHint() } }
    }

    func setHint(_ text: String, in environment: EnvironmentValues, isDictating: Bool) {
        self.isDictating = isDictating && currentEditor() != nil
        hintColor = NSColor(PaneInk.placeholder.resolve(in: environment))
        hint = text
    }

    override var font: NSFont? {
        didSet { refreshHint() }
    }

    // AppKit hides the placeholder once a search prefix occupies the field.
    private var inlineHint: NSTextField?
    var showsHintAfterText = false {
        didSet {
            guard showsHintAfterText != oldValue else { return }
            inlineHint?.removeFromSuperview()
            inlineHint = nil
            guard showsHintAfterText, let hint, let font else { return }
            let label = NSTextField(labelWithString: hint)
            label.font = font
            label.setAccessibilityElement(false)
            label.translatesAutoresizingMaskIntoConstraints = false
            addSubview(label)
            let width = ((stringValue + " ") as NSString).size(withAttributes: [.font: font]).width
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: width).isActive = true
            label.firstBaselineAnchor.constraint(equalTo: firstBaselineAnchor).isActive = true
            inlineHint = label
            refreshHint()
        }
    }

    private func refreshHint() {
        inlineHint?.textColor = hintColor
        inlineHint?.isHidden = isDictating
        placeholderAttributedString = (isDictating ? nil : hint).map {
            NSAttributedString(
                string: $0,
                attributes: [
                    .foregroundColor: hintColor, .font: font ?? .preferredFont(forTextStyle: .body),
                ])
        }
        // An open field editor keeps the placeholder it started with.
        if let editor = currentEditor() { _ = cell?.setUpFieldEditorAttributes(editor) }
    }

    override init(frame: NSRect) {
        super.init(frame: frame)
        isBordered = false
        drawsBackground = false
        focusRingType = .none
        lineBreakMode = .byTruncatingTail
        cell?.isScrollable = true
        // Else ⌃N and ⌃P scroll the typed line up out of the field.
        usesSingleLineMode = true
        setContentHuggingPriority(.defaultLow, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
    }

    required init?(coder: NSCoder) {
        super.init(coder: coder)
    }

    func updateText(_ text: String) {
        guard stringValue != text else { return }
        stringValue = text
        moveCaretToEnd()
    }

    // Taking focus would make ⌘C miss the selection on the page.
    func restoreFocus() {
        if let text = window?.pageText, text.selectedRange().length > 0 { return }
        takeFocus()
    }

    func takeFocus() {
        guard currentEditor() == nil, let window else { return }
        window.makeFirstResponder(self)
        moveCaretToEnd()
    }

    private func moveCaretToEnd() {
        currentEditor()?.selectedRange = NSRange(location: stringValue.utf16.count, length: 0)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        window?.makeFirstResponder(self)
    }
}

extension NSWindow {
    var pageText: NSTextView? {
        guard let text = firstResponder as? NSTextView, !text.isEditable else { return nil }
        return text
    }
}
