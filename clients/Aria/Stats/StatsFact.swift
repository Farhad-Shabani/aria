import SwiftUI

struct StatsFact: Equatable {
    private static let leastWords = 100
    /// The typing speed `estimated_time_saved` is measured against.
    private static let typingWordsPerMinute = 50
    private static let leastTimesTyping = 1.2

    let start: String
    let number: String
    let end: String
    let help: String

    static func all(_ dictation: DictationSummary) -> [StatsFact] {
        guard dictation.words >= leastWords else { return [] }
        var facts: [StatsFact] = []
        if let saved = dictation.estimatedTimeSaved {
            facts.append(
                StatsFact(
                    start: "You saved", number: saved.roundedText, end: "by speaking",
                    help: "An estimate, compared with typing \(typingWordsPerMinute) words a minute"))
        }
        if let speed = dictation.wordsPerMinute { facts.append(speaking(at: speed)) }
        if let lastWeek = dictation.wordsLast7Days, lastWeek != dictation.words {
            facts.append(spoken(dictation.words, book: dictation.bookText))
        }
        return facts
    }

    private static func speaking(at speed: UInt32) -> StatsFact {
        let start = "You speak"
        let words = speed.counted("word", "words")
        let times = Double(speed) / Double(typingWordsPerMinute)
        guard times >= leastTimesTyping else {
            return StatsFact(start: start, number: words, end: "a minute", help: "With your pauses")
        }
        return StatsFact(
            start: start, number: "\(times.formatted(.number.precision(.fractionLength(0...1))))× as fast",
            end: "as people type",
            help: "With pauses, you speak \(words) a minute. People type about \(typingWordsPerMinute).")
    }

    private static func spoken(_ words: UInt64, book: String?) -> StatsFact {
        StatsFact(
            start: "You’ve spoken", number: words.counted("word", "words"), end: book ?? "so far",
            help: book == nil ? "Every word Aria has counted" : "A book is about 80,000 words")
    }
}

struct StatsFactView<Dim: ShapeStyle>: View {
    let fact: StatsFact
    let dim: Dim

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(fact.start).font(.subheadline).foregroundStyle(dim)
            Text(fact.number).font(.title3.weight(.semibold)).monospacedDigit()
            Text(fact.end).font(.subheadline).foregroundStyle(dim)
        }
        .lineLimit(1)
        .minimumScaleFactor(0.8)
        .frame(maxWidth: .infinity, alignment: .leading)
        .help(fact.help)
        .accessibilityElement(children: .combine)
    }
}
