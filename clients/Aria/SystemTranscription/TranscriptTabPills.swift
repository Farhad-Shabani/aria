import SwiftUI

struct TranscriptTabPills: View {
    let tabs: TranscriptTabs
    let choose: (TranscriptTabs.Tab) -> Void

    var body: some View {
        let current = tabs.current
        let items = tabs.items
        GeometryReader { geometry in
            ScrollViewReader { proxy in
                ScrollView(.horizontal) {
                    HStack(spacing: 6) {
                        ForEach(items) { item in
                            PanePill(
                                title: item.title, icon: Image(systemName: item.symbol),
                                isSelected: item.tab == current,
                                namesSelected: true
                            ) { choose(item.tab) }
                            .frame(maxWidth: geometry.size.width)
                        }
                    }
                }
                .scrollIndicators(.hidden)
                .scrollBounceBehavior(.basedOnSize, axes: .horizontal)
                .onChange(of: current, initial: true) { proxy.scrollTo(current) }
                .onChange(of: items) { proxy.scrollTo(current) }
            }
        }
        .frame(height: PaneMetrics.pillHeight)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Transcript Sections")
    }
}
