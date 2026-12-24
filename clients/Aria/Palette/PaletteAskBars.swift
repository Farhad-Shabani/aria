import SwiftUI

/// The bars of a page whose text takes a question. The field keeps the place search has, so the
/// title sits under it. With nothing to ask about, the title takes that place.
struct PaletteAskBars<Title: View, Detail: View, Content: View, Bottom: View>: View {
    @ObservedObject var controller: PaletteController
    @ViewBuilder let title: Title
    @ViewBuilder let detail: Detail
    @ViewBuilder let content: Content
    @ViewBuilder let bottom: Bottom

    var body: some View {
        let field = controller.askField
        PaletteBars {
            PaletteBackBar(back: controller.escape) {
                if let field {
                    PaletteFollowUpField(controller: controller, field: field)
                } else {
                    titleLine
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
