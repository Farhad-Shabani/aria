import SwiftUI

enum PaletteBarMetrics {
    /// The list's padding, where a row's highlight starts.
    static let listInset = PaneMetrics.inset
    /// Where a row's symbol column starts. The bars line up with it.
    static let leading = listInset + PaletteRowMetrics.padding
    static let textStart = leading + PaletteRowMetrics.symbolWidth + PaletteRowMetrics.columnSpacing
    /// Twice the radius, so the header is a capsule that curves as the pane's corners do.
    static let headerHeight = PaneMetrics.radius * 2
    static let paneGap: CGFloat = 8
    static let pillHeight: CGFloat = 22
    /// As tall as the footer, and as the strip above the rows.
    static let barHeight = listInset + pillHeight
}

/// The content fades out at its top and bottom, so nothing rules it off from
/// the subheader and footer.
struct PaletteBars<Header: View, Subheader: View, Content: View, Bottom: View>: View {
    /// A form's controls keep the system's colors.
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
            // The subheader and footer take room from the content rather than
            // inset it: a list scrolled as its inset changes lands off its first row.
            VStack(spacing: 0) {
                subheader.paneInk()
                inkedContent
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .mask { PageFade() }
                    .paletteSelectionHighlight()
                    // Clears the pane's rounded corners.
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
}

private struct PageFade: View {
    /// The list's own padding, so a list at rest loses no row to it.
    private static let reach = PaletteBarMetrics.listInset

    var body: some View {
        VStack(spacing: 0) {
            // Clear at first, so a row scrolling away never crosses the pane's lit rim.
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
