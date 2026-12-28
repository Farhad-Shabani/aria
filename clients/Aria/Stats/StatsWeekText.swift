struct StatsWeekText: Equatable {
    let number: String
    let unit: String
    let line: String?

    init(_ dictation: DictationSummary, today: CalendarDay) {
        let headline = dictation.headline?.text(today: today)
        if dictation.days == [DayWords(date: today, words: dictation.words)] {
            self.init(words: dictation.words, line: headline ?? "Your first words with Aria")
        } else if let words = dictation.wordsLast7Days {
            self.init(words: words, when: " in the last 7 days", line: headline)
        } else {
            self.init(words: dictation.words, when: " in all", line: headline)
        }
    }

    init(_ day: DayWords) {
        self.init(words: day.words, line: day.date.longText)
    }

    private init(words: UInt64, when: String = "", line: String?) {
        number = words.formatted()
        unit = (words == 1 ? "word" : "words") + when
        self.line = line
    }
}
