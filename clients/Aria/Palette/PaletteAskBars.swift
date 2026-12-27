import SwiftUI

struct PaletteAskBars<Title: View, Detail: View, Content: View, Bottom: View>: View {
    private let placeWidth: CGFloat = 260

    @ObservedObject var controller: PaletteController
    @ViewBuilder let title: Title
    @ViewBuilder let detail: Detail
    @ViewBuilder let content: Content
    @ViewBuilder let bottom: Bottom

    var body: some View {
        let field = controller.askField
        let tabs = controller.tabs
        PaletteBars {
            HStack(spacing: 0) {
                PaletteBackBar(back: controller.escape) {
                    // Tabs replace the title line, so the title is renamed here.
                    if let field, tabs == nil || !controller.model.isRenaming {
                        PaletteFollowUpField(controller: controller, field: field)
                        if tabs != nil { place }
                    } else {
                        titleLine
                    }
                }
                if let button = controller.inputButton {
                    PaletteInputButton(controller: controller, button: button)
                }
            }
        } subheader: {
            if let tabs {
                if tabs.items.count > 1 {
                    TranscriptTabPills(tabs: tabs) { controller.choose($0) }.paletteSubheader()
                }
            } else if field != nil {
                titleLine.paletteSubheader()
            }
        } content: {
            content
        } bottom: {
            bottom
        }
    }

    private var titleLine: some View {
        PaletteTitleLine {
            title
        } detail: {
            detail
        }
    }

    private var place: some View {
        HStack(spacing: 4) {
            title
            Text("·").accessibilityHidden(true)
            detail.layoutPriority(1)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .lineLimit(1)
        .frame(maxWidth: placeWidth, alignment: .trailing)
    }
}
