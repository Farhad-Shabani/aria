import SwiftUI

struct PaletteAskBars<Title: View, Detail: View, Content: View, Bottom: View>: View {
    @ObservedObject var controller: PaletteController
    @ViewBuilder let title: Title
    @ViewBuilder let detail: Detail
    @ViewBuilder let content: Content
    @ViewBuilder let bottom: Bottom

    var body: some View {
        let field = controller.askField
        PaletteBars {
            HStack(spacing: 0) {
                PaletteBackBar(back: controller.escape) {
                    if let field {
                        PaletteFollowUpField(controller: controller, field: field)
                    } else {
                        titleLine
                    }
                }
                if controller.model.page == .chat {
                    PaletteSendButton(title: "Send", action: controller.sendFollowUp)
                        .disabled(controller.model.isRenaming || !controller.chats.canSend(controller.model.followUp))
                }
            }
        } subheader: {
            if field != nil {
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
}
