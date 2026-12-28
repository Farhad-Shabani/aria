import SwiftUI

struct PaletteStatsPage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var stats: StatsState
    @ObservedObject var settings: AllSettings
    @Environment(\.colorScheme) private var colorScheme

    var body: some View {
        PaletteBars {
            PaletteHeader(back: controller.escape) { Text(PaletteCommand.stats.title) }
        } content: {
            content
        } bottom: {
            PaletteFooter {
                NoticeText(notice: controller.settingFailure)
            } actions: {
                PaletteFooterActions(
                    actions: controller.actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
            }
        }
        .task { await stats.run() }
        // The footer shows it, but focus stays put, so VoiceOver would miss it.
        .onChange(of: controller.settingFailure) { _, failure in
            if let failure { NSAccessibility.announce(failure) }
        }
    }

    @ViewBuilder
    private var content: some View {
        switch stats.phase {
        case .loading: PalettePageProgress("Loading your stats…")
        case .failed(let failure):
            ContentUnavailableView(
                "Stats Unavailable", systemImage: "exclamationmark.triangle",
                description: Text(markdown: failure.message))
        case .loaded(.off):
            ContentUnavailableView {
                Label("Stats Are Off", symbol: SettingsPane.stats.symbol)
            } description: {
                Text("Turn them on to count the words you dictate.")
            }
        case .loaded(.empty): NoDictationView()
        case .loaded(.available(let summary)):
            if let dictation = summary.dictation, let sea = stats.sea {
                numbers(dictation, sea: sea, today: summary.today)
            } else {
                NoDictationView()
            }
        }
    }

    private func numbers(_ dictation: DictationSummary, sea: WordSea, today: CalendarDay) -> some View {
        VStack(alignment: .leading, spacing: 20) {
            StatsWeekView(
                dictation: dictation, sea: sea, today: today, todayColor: BrandColor.text(in: colorScheme).color,
                leading: PaletteBarMetrics.leading)
            facts(dictation).padding(.horizontal, PaletteBarMetrics.leading)
        }
        .padding(.vertical, 16)
    }

    @ViewBuilder
    private func facts(_ dictation: DictationSummary) -> some View {
        let facts = StatsFact.all(dictation)
        if !facts.isEmpty {
            HStack { ForEach(facts, id: \.start) { StatsFactView(fact: $0, dim: PaneInk.dim) } }
        }
    }
}
