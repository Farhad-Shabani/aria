import SwiftUI

enum PaletteBarMetrics {
    /// The list's padding, where a row's highlight starts.
    static let listInset = PaneMetrics.inset
    /// Where a row's symbol column starts. The bars line up with it.
    static let leading = listInset + PaletteRowMetrics.padding
    static let textStart = leading + PaletteRowMetrics.symbolWidth + PaletteRowMetrics.columnSpacing
    static let headerHeight = PaneMetrics.radius * 2
    static let buttonSide = headerHeight - listInset * 2
    static let paneGap: CGFloat = 8
    static let pillHeight: CGFloat = 22
    static let barHeight = listInset + pillHeight
}

struct PaletteBars<Header: View, Subheader: View, Content: View, Bottom: View>: View {
    var holdsForm = false
    @ViewBuilder let header: Header
    @ViewBuilder let subheader: Subheader
    @ViewBuilder let content: Content
    @ViewBuilder let bottom: Bottom
    @Environment(\.paletteGround) private var ground

    var body: some View {
        VStack(spacing: PaletteBarMetrics.paneGap) {
            header
                .paneInk()
                .frame(maxWidth: .infinity)
                .frame(height: PaletteBarMetrics.headerHeight)
                .background { light }
            // Changing scroll insets during a scroll can leave the first row out of view.
            VStack(spacing: 0) {
                subheader.paneInk()
                inkedContent
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .mask { PageFade() }
                    .paletteSelectionHighlight()
                    .contentMargins(.vertical, PaletteBarMetrics.listInset, for: .scrollIndicators)
                bottom.paneInk()
            }
            .background { light }
        }
    }

    @ViewBuilder
    private var inkedContent: some View {
        if holdsForm { content } else { content.paneInk() }
    }

    @ViewBuilder
    private var light: some View {
        if ground == .glass { PaneLight() }
    }
}

extension PaletteBars where Subheader == EmptyView {
    init(
        holdsForm: Bool = false, @ViewBuilder header: () -> Header, @ViewBuilder content: () -> Content,
        @ViewBuilder bottom: () -> Bottom
    ) {
        self.init(
            holdsForm: holdsForm, header: header, subheader: { EmptyView() }, content: content, bottom: bottom)
    }
}

extension View {
    func paletteSubheader() -> some View {
        frame(height: PaletteBarMetrics.pillHeight)
            .padding(.top, PaletteBarMetrics.listInset)
            .padding(.horizontal, PaletteBarMetrics.leading)
    }

    func paletteBarButton(on fill: some ShapeStyle) -> some View {
        font(.title3)
            .frame(width: PaletteBarMetrics.buttonSide, height: PaletteBarMetrics.buttonSide)
            .background(fill, in: Circle())
            .contentShape(Circle())
    }
}

private struct PageFade: View {
    private static let reach = PaletteBarMetrics.listInset

    var body: some View {
        VStack(spacing: 0) {
            LinearGradient(
                stops: [.init(color: .clear, location: 0.5), .init(color: .black, location: 1)],
                startPoint: .top, endPoint: .bottom
            )
            .frame(height: Self.reach)
            Color.black
            LinearGradient(colors: [.black, .clear], startPoint: .top, endPoint: .bottom)
                .frame(height: Self.reach)
        }
    }
}
