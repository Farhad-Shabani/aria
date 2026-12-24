import AppKit
import SwiftUI

/// A borderless one-line field that takes the keys, with its text selected, as soon as it is in a
/// window.
final class FocusingTextField: NSTextField {
    // Ghost text overlaps the placeholder until dictation inserts the first words.
    var hint: String? {
        didSet { if hint != oldValue { refreshHint() } }
    }

    var isDictating = false {
        didSet { refreshHint() }
    }

    private var hintColor = NSColor.placeholderTextColor {
        didSet { if hintColor != oldValue { refreshHint() } }
    }

    func setHint(_ text: String, in environment: EnvironmentValues) {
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

    func restoreFocus() {
        guard currentEditor() == nil, let window else { return }
        window.makeFirstResponder(self)
        currentEditor()?.selectedRange = NSRange(location: stringValue.utf16.count, length: 0)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        window?.makeFirstResponder(self)
    }
}
