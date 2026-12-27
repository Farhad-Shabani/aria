import SwiftUI

/// Every action on the page or its selected row, with its key.
struct PaletteActionsMenu: View {
    @ObservedObject var controller: PaletteController
    /// Observed because the actions read history state.
    @ObservedObject var history: HistoryState

    var body: some View {
        let index = controller.model.menuIndex
        let actions = index == nil ? [] : controller.actions
        PaneMenu(
            label: "Actions",
            rows: index.map { _ in
                actions.map { PaneMenuRow(id: $0.id, title: $0.title, key: $0.key, isEnabled: $0.isEnabled) }
            },
            selected: index.flatMap { actions.indices.contains($0) ? actions[$0].id : nil },
            margins: EdgeInsets(
                top: 0, leading: 0, bottom: PaletteBarMetrics.barHeight + 4, trailing: PaletteBarMetrics.listInset),
            note: controller.model.page == .commands ? "⌘1–9 runs that prompt on this." : nil,
            hover: { id in
                guard let index = actions.firstIndex(where: { $0.id == id }),
                    controller.model.hoverSelectsMenu(at: index)
                else { return }
                controller.model.selectMenu(at: index)
            },
            choose: { id in
                if let index = actions.firstIndex(where: { $0.id == id }) { controller.runMenuAction(at: index) }
            }
        )
    }
}
