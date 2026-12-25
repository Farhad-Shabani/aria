import AppKit
import InputMethodKit

@MainActor
enum FocusedField {
    static let composer = Composer()

    fileprivate static weak var client: ClientField?

    static func `in`(_ process: pid_t) -> (any MarkedTextField)? {
        guard let client, let app = NSWorkspace.shared.frontmostApplication,
            app.processIdentifier == process, client.bundleIdentifier == app.bundleIdentifier
        else { return nil }
        return client
    }
}

/// macOS makes one for each app's text input. It never handles keys, so
/// typing works as if it weren't there.
@objc(AriaInputController)
final class InputController: IMKInputController {
    @MainActor private var field: ClientField?

    override func activateServer(_ sender: Any?) {
        super.activateServer(sender)
        withField { FocusedField.client = $0 }
    }

    override func deactivateServer(_ sender: Any?) {
        withField {
            FocusedField.composer.leave($0)
            if FocusedField.client === $0 { FocusedField.client = nil }
        }
        super.deactivateServer(sender)
    }

    override func commitComposition(_ sender: Any?) {
        withField { FocusedField.composer.leave($0) }
    }

    override func recognizedEvents(_ sender: Any?) -> Int { 0 }

    private func withField(_ body: @MainActor (ClientField) -> Void) {
        // Safe because InputMethodKit calls its controllers on the main thread,
        // which `assumeIsolated` checks.
        nonisolated(unsafe) let controller = self
        MainActor.assumeIsolated {
            let field = controller.field ?? ClientField(controller)
            controller.field = field
            body(field)
        }
    }
}

@MainActor
private final class ClientField: MarkedTextField {
    private static let atMarkedTextOrCaret = NSRange(location: NSNotFound, length: 0)

    private weak var controller: IMKInputController?

    init(_ controller: IMKInputController) {
        self.controller = controller
    }

    private var client: (any IMKTextInput)? { controller?.client() }

    var bundleIdentifier: String? { client?.bundleIdentifier() }

    var markedRange: NSRange { client?.markedRange() ?? Self.atMarkedTextOrCaret }

    var selectedRange: NSRange { client?.selectedRange() ?? Self.atMarkedTextOrCaret }

    func mark(_ text: String) {
        client?.setMarkedText(
            text, selectionRange: NSRange(location: text.utf16.count, length: 0),
            replacementRange: Self.atMarkedTextOrCaret)
    }

    func insert(_ text: String) {
        client?.insertText(text, replacementRange: Self.atMarkedTextOrCaret)
    }
}
