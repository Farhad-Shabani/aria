import SwiftUI

struct PaletteHeader<Title: View, Detail: View>: View {
    let back: () -> Void
    @ViewBuilder let title: Title
    @ViewBuilder let detail: Detail

    var body: some View {
        PaletteBackBar(back: back) {
            PaletteTitleLine {
                title
            } detail: {
                detail
            }
        }
    }
}

extension PaletteHeader where Detail == EmptyView {
    init(back: @escaping () -> Void, @ViewBuilder title: () -> Title) {
        self.init(back: back, title: title, detail: { EmptyView() })
    }
}

struct PaletteBackBar<Content: View>: View {
    /// As far from the end as from the top, so Back sits in the middle of the capsule's curve.
    private static var inset: CGFloat { (PaletteBarMetrics.headerHeight - PaletteBackButton.side) / 2 }

    let back: () -> Void
    @ViewBuilder let content: Content

    var body: some View {
        HStack(spacing: PaletteBarMetrics.textStart - Self.inset - PaletteBackButton.side) {
            PaletteBackButton(action: back)
            content
        }
        .padding(.leading, Self.inset)
        .padding(.trailing, PaletteBarMetrics.leading)
    }
}

struct PaletteTitleLine<Title: View, Detail: View>: View {
    @ViewBuilder let title: Title
    @ViewBuilder let detail: Detail

    var body: some View {
        HStack(spacing: 10) {
            title
                .font(.headline)
                .lineLimit(1)
                .frame(maxWidth: .infinity, alignment: .leading)
            detail
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)
        }
    }
}
