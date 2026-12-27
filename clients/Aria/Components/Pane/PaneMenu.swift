import SwiftUI

struct PaneMenuRow<ID: Hashable>: Identifiable {
    let id: ID
    let title: String
    var key: PanelKey?
    var isEnabled = true
    /// Choosing it opens another list in the same menu.
    var opensList = false
    /// A thin line sets it apart from the rows above.
    var startsGroup = false
}

/// The actions that open over a pane's footer. Its owner has the keys and the selection.
struct PaneMenu<ID: Hashable>: View {
    private let width: CGFloat = 260
    private let rowHeight: CGFloat = 28
    private let inset: CGFloat = 6
    /// Keeps the menu's corners parallel to a selected row's.
    private var shape: RoundedRectangle { .pane(radius: PaneMetrics.innerRadius + inset) }

    let label: String
    /// `nil` while the menu is closed.
    let rows: [PaneMenuRow<ID>]?
    let selected: ID?
    /// How far it stays from the view it opens over. It scrolls when its rows don't fit.
    let margins: EdgeInsets
    /// Shows under the rows.
    var note: String?
    /// Goes back to the list that opened this one, and names this one above its rows.
    var back: (() -> Void)?
    let hover: (ID) -> Void
    let choose: (ID) -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        Group {
            if let rows {
                menu(rows)
                    .transition(
                        reduceMotion ? .opacity : .opacity.combined(with: .scale(scale: 0.96, anchor: .bottomTrailing)))
            }
        }
        .animation(.paletteQuick, value: rows == nil)
        .paneInk()
    }

    private func menu(_ rows: [PaneMenuRow<ID>]) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            if let back { header(back) }
            ViewThatFits(in: .vertical) {
                list(rows).padding(inset)
                ScrollViewReader { proxy in
                    ScrollView { list(rows).padding(.horizontal, inset).paletteScrollBar() }
                        // Unlike padding, a margin also keeps a row that scrolls into view off the edge.
                        .contentMargins(.vertical, inset, for: .scrollContent)
                        .onChange(of: selected) { _, selected in if let selected { proxy.scrollTo(selected) } }
                }
            }
            .id(label)
        }
        .frame(width: width)
        .clipShape(shape)
        .background {
            shape
                .fill(PaneGround.tint(for: scheme))
                .background(.regularMaterial, in: shape)
        }
        .overlay { shape.strokeBorder(PaneInk.chip) }
        .shadow(color: .black.opacity(scheme == .light ? 0.2 : 0.33), radius: 12, y: 4)
        .padding(margins)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(label)
    }

    private func list(_ rows: [PaneMenuRow<ID>]) -> some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(rows) { row in
                if row.startsGroup { line.padding(.vertical, 5) }
                button(row)
            }
            if let note {
                Text(note)
                    .font(.caption)
                    .foregroundStyle(PaneInk.dim)
                    .padding(.horizontal, 8)
                    .padding(.top, 6)
                    .padding(.bottom, 2)
            }
        }
    }

    private func button(_ row: PaneMenuRow<ID>) -> some View {
        Button {
            choose(row.id)
        } label: {
            HStack {
                Text(row.title).lineLimit(1)
                Spacer(minLength: 12)
                if let key = row.key {
                    PanelKeyCap(key.label).accessibilityHidden(true)
                } else if row.opensList {
                    Image(systemName: "chevron.right").imageScale(.small).foregroundStyle(PaneInk.dim)
                        .accessibilityHidden(true)
                }
            }
            .padding(.horizontal, 8)
            .frame(minHeight: rowHeight)
            .selectionFill(row.id == selected)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!row.isEnabled)
        .onContinuousHover { phase in
            if case .active = phase { hover(row.id) }
        }
        .accessibilityAddTraits(row.id == selected ? .isSelected : [])
        .id(row.id)
    }

    private func header(_ back: @escaping () -> Void) -> some View {
        VStack(spacing: 0) {
            Button(action: back) {
                HStack(spacing: 6) {
                    Image(systemName: "chevron.left").imageScale(.small).accessibilityHidden(true)
                    Text(label)
                    Spacer(minLength: 0)
                }
                .foregroundStyle(PaneInk.dim)
                .padding(.horizontal, 8)
                .frame(minHeight: rowHeight)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("Back")
            .accessibilityLabel("Back")
            line
        }
        .padding([.horizontal, .top], inset)
    }

    private var line: some View {
        Rectangle().fill(PaneInk.chip).frame(height: 1).padding(.horizontal, 8).accessibilityHidden(true)
    }
}
