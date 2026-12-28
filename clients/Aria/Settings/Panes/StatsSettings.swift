import SwiftUI

private enum Layout {
    static let margin: CGFloat = 20
    static let spacing: CGFloat = 10
    static let cardShape = RoundedRectangle(cornerRadius: 12, style: .continuous)
    static let leastWeekHeight: CGFloat = 240
    static let horizon = 0.5
    static let cardPadding: CGFloat = 14
    static let daysBeforeYear = 28
}

struct StatsSettings: View {
    @ObservedObject var stats: StatsState

    var body: some View {
        switch stats.phase {
        case .loading: ProgressView().controlSize(.small).accessibilityLabel("Loading")
        case .failed(let failure):
            ContentUnavailableView {
                Label("Stats Unavailable", systemImage: "exclamationmark.triangle")
            } description: {
                Text(markdown: failure.message)
            } actions: {
                Button("Try Again", action: stats.reload)
            }
        case .loaded(.off), .loaded(.empty): EmptyView()
        case .loaded(.available(let summary)):
            GeometryReader { proxy in
                ScrollView {
                    VStack(spacing: Layout.spacing) {
                        if let dictation = summary.dictation, let sea = stats.sea {
                            week(dictation, sea: sea, today: summary.today)
                            facts(dictation)
                            if let grid = stats.grid, hasYear(dictation, today: summary.today) {
                                year(grid, activeDays: dictation.activeDaysThisMonth)
                            }
                        } else {
                            NoDictationView().padding(.vertical, Layout.margin)
                        }
                        otherUse(summary)
                    }
                    .padding([.horizontal, .bottom], Layout.margin)
                    .frame(minHeight: proxy.size.height, alignment: .top)
                }
            }
        }
    }

    private func week(_ dictation: DictationSummary, sea: WordSea, today: CalendarDay) -> some View {
        StatsWeekView(
            dictation: dictation, sea: sea, today: today, todayColor: BrandColor.glow.color, leading: Layout.margin
        )
        .padding(.vertical, Layout.cardPadding)
        .frame(minHeight: Layout.leastWeekHeight)
        .background {
            LinearGradient(
                stops: [
                    .init(color: BrandColor.deep.color, location: 0),
                    .init(color: BrandColor.haze.color, location: Layout.horizon),
                    .init(color: BrandColor.deep.color, location: 1),
                ], startPoint: .top, endPoint: .bottom
            )
            .overlay { SeaGrain(horizon: Layout.horizon) }
        }
        .clipShape(Layout.cardShape)
        .overlay { Layout.cardShape.strokeBorder(BrandColor.hairline) }
        // The card is dark in light mode too, so what it holds needs dark-mode ink.
        .environment(\.colorScheme, .dark)
    }

    @ViewBuilder
    private func facts(_ dictation: DictationSummary) -> some View {
        let facts = StatsFact.all(dictation)
        if !facts.isEmpty {
            HStack(spacing: Layout.spacing) {
                ForEach(facts, id: \.start) { StatsFactView(fact: $0, dim: .secondary).statsCard() }
            }
        }
    }

    private func hasYear(_ dictation: DictationSummary, today: CalendarDay) -> Bool {
        dictation.days.first.map { $0.date <= today.adding(days: -Layout.daysBeforeYear) } ?? false
    }

    private func year(_ grid: StatsGrid, activeDays: UInt32?) -> some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("Your Year").font(.headline)
                    if let activeDays {
                        Text(activeDays.counted("active day this month", "active days this month"))
                            .font(.callout)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Picker("Group words by", selection: $stats.grouping) {
                    ForEach(StatsGrid.Grouping.allCases, id: \.self) { Text($0.title) }
                }
                .pickerStyle(.segmented)
                .controlSize(.small)
                .labelsHidden()
                .fixedSize()
            }
            StatsGridView(grid: grid)
        }
        .statsCard()
    }

    @ViewBuilder
    private func otherUse(_ summary: StatsSummary) -> some View {
        if summary.transcribedDuration != nil || summary.answeredQuestions != nil {
            VStack(spacing: 8) {
                if let transcribed = summary.transcribedDuration {
                    row("Transcriptions", transcribed.roundedText)
                }
                if let questions = summary.answeredQuestions {
                    row("Chats", questions.counted("question", "questions"))
                }
            }
            .statsCard()
        }
    }

    private func row(_ title: String, _ value: String) -> some View {
        HStack {
            Text(title)
            Spacer()
            Text(value).foregroundStyle(.secondary)
        }
        .accessibilityElement(children: .combine)
    }
}

extension View {
    fileprivate func statsCard() -> some View {
        padding(Layout.cardPadding)
            .background(.primary.opacity(0.045), in: Layout.cardShape)
            .overlay { Layout.cardShape.strokeBorder(.primary.opacity(0.06)) }
    }
}
