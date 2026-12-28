import SwiftUI

struct StatsWeekView: View {
    let dictation: DictationSummary
    let sea: WordSea
    let today: CalendarDay
    let todayColor: Color
    let leading: CGFloat
    @State private var pointed: Int?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            heading.padding(.horizontal, leading)
            WordSeaView(sea: sea, todayColor: todayColor, marked: pointed)
            days
        }
        .overlay { pointing }
        .paneInk()
    }

    private var heading: some View {
        let text = pointed.map { StatsWeekText(sea.last7Days[$0]) } ?? StatsWeekText(dictation, today: today)
        return VStack(alignment: .leading, spacing: 2) {
            HStack(alignment: .firstTextBaseline, spacing: 7) {
                Text(text.number).font(.largeTitle.weight(.semibold)).monospacedDigit()
                Text(text.unit).font(.title3).foregroundStyle(PaneInk.dim)
            }
            // Reserve the line so the graph doesn't move on hover.
            Text(text.line ?? " ").foregroundStyle(PaneInk.dim)
        }
        .lineLimit(1)
        .accessibilityElement(children: .combine)
    }

    private var days: some View {
        HStack(spacing: 0) {
            ForEach(sea.last7Days.indices, id: \.self) { index in
                let day = sea.last7Days[index]
                let isToday = day.date == today
                Text(isToday ? "Today" : day.date.formatted { $0.weekday(.abbreviated) })
                    .font(.caption)
                    .foregroundStyle(index == pointed || (isToday && pointed == nil) ? PaneInk.text : PaneInk.dim)
                    .frame(maxWidth: .infinity)
                    .accessibilityLabel(day.text)
            }
        }
        .padding(.horizontal, Swell.margin)
        .padding(.top, 8)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Words on each of the last 7 days")
    }

    private var pointing: some View {
        GeometryReader { proxy in
            Color.clear
                .contentShape(Rectangle())
                .onContinuousHover { phase in
                    switch phase {
                    case .active(let location):
                        pointed = WordSeaView.day(at: location.x, width: proxy.size.width)
                    case .ended: pointed = nil
                    }
                }
        }
        .accessibilityHidden(true)
    }
}
