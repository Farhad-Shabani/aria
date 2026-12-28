import SwiftUI

struct CallActionsMenu: View {
    private static let margin: CGFloat = 8

    @ObservedObject var menu: CallMenu

    var body: some View {
        let back: (() -> Void)? = menu.list == .prompts ? { menu.back() } : nil
        PaneMenu(
            label: menu.list == .prompts ? "Run Prompt" : "Actions",
            rows: menu.isOpen ? menu.actions.map(row) : nil,
            selected: menu.selected,
            margins: EdgeInsets(
                top: PaneLayout.call.barHeight + PaneLayout.call.gap + Self.margin, leading: 0,
                bottom: CallMetrics.footerHeight + 4, trailing: Self.margin),
            back: back, hover: { menu.hover($0) }, choose: { menu.choose($0) }
        )
    }

    private func row(_ action: CallAction) -> PaneMenuRow<CallAction.ID> {
        PaneMenuRow(
            id: action.id, title: action.title, isEnabled: action.isEnabled, opensList: action.kind == .runPrompt,
            startsGroup: [.deleteYourWords, .refuseNote].contains(action.kind))
    }
}
