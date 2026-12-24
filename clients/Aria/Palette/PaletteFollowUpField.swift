import AppKit
import SwiftUI

/// Built on AppKit, as the search field is, so it takes the keys back after another page.
struct PaletteFollowUpField: NSViewRepresentable {
    @ObservedObject var controller: PaletteController
    let field: PaletteActions.AskField

    func makeNSView(context: Context) -> FocusingTextField {
        let field = FocusingTextField()
        field.cell?.wraps = false
        field.font = .preferredFont(forTextStyle: .title3)
        field.setAccessibilityLabel("Question")
        field.delegate = context.coordinator
        return field
    }

    func updateNSView(_ field: FocusingTextField, context: Context) {
        context.coordinator.controller = controller
        let (hint, isEnabled) =
            switch self.field {
            // Off while a name is edited, so the name field keeps focus.
            case .on(let hint): (hint, !controller.model.isRenaming)
            case .off(let hint): (hint, false)
            }
        field.isEnabled = isEnabled
        field.setHint(hint, in: context.environment)
        if field.stringValue != controller.model.followUp { field.stringValue = controller.model.followUp }
        if isEnabled { field.restoreFocus() }
    }

    func makeCoordinator() -> Coordinator { Coordinator(controller: controller) }

    @MainActor
    final class Coordinator: NSObject, NSTextFieldDelegate {
        var controller: PaletteController

        init(controller: PaletteController) { self.controller = controller }

        func controlTextDidChange(_ notification: Notification) {
            guard let field = notification.object as? NSTextField else { return }
            controller.model.followUp = field.stringValue
        }

        func control(_ control: NSControl, textView: NSTextView, doCommandBy selector: Selector) -> Bool {
            guard selector == #selector(NSResponder.insertNewline(_:)) else { return false }
            controller.returnOnFollowUp()
            return true
        }
    }
}
