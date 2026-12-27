import AppKit

final class CodeCardBar: NSView {
    static let buttonSide: CGFloat = 24

    let card: CodeCard
    private let button: NSButton
    private let copy: () -> Void

    init(card: CodeCard, style: MarkdownStyle, copy: @escaping () -> Void) {
        self.card = card
        self.copy = copy
        button = NSButton(
            image: NSImage(systemSymbolName: "doc.on.doc", accessibilityDescription: nil) ?? NSImage(), target: nil,
            action: #selector(copyCode))
        super.init(frame: .zero)

        let label = NSTextField(labelWithString: card.language ?? "")
        label.font = style.caption
        label.textColor = style.dim
        button.target = self
        button.isBordered = false
        button.symbolConfiguration = .init(textStyle: .caption1)
        button.contentTintColor = style.dim
        button.toolTip = "Copy Code"
        button.setAccessibilityLabel("Copy Code")
        button.refusesFirstResponder = true

        for view in [label, button] {
            view.translatesAutoresizingMaskIntoConstraints = false
            addSubview(view)
            view.centerYAnchor.constraint(equalTo: centerYAnchor).isActive = true
        }
        NSLayoutConstraint.activate([
            label.leadingAnchor.constraint(equalTo: leadingAnchor, constant: CodeCard.padding),
            button.trailingAnchor.constraint(equalTo: trailingAnchor, constant: -6),
            button.widthAnchor.constraint(equalToConstant: Self.buttonSide),
            button.heightAnchor.constraint(equalToConstant: Self.buttonSide),
        ])
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { nil }

    // Drags on the first line must reach the text beneath the bar.
    override func hitTest(_ point: NSPoint) -> NSView? {
        let hit = super.hitTest(point)
        return hit === button ? hit : nil
    }

    override func resetCursorRects() { addCursorRect(button.frame, cursor: .arrow) }

    @objc private func copyCode() { copy() }
}
