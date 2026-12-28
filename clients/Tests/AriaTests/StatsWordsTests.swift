import XCTest

@testable import Aria

final class StatsWordsTests: XCTestCase {
    private let today = CalendarDay.at("2026-12-27")

    private func text(_ dictation: DictationSummary) -> StatsWeekText {
        StatsWeekText(dictation, today: today)
    }

    private func sentences(_ dictation: DictationSummary) -> [String] {
        StatsFact.all(dictation).map { "\($0.start) \($0.number) \($0.end)" }
    }

    func testADaySaysItsWordsAndDate() {
        let text = StatsWeekText(DayWords(date: .at("2026-12-23"), words: 441))
        XCTAssertEqual([text.number, text.unit, text.line], ["441", "words", "Wednesday, December 23"])
    }

    func testTheNumberIsTheWeeksUntilAWeekPassesWithoutWords() {
        let first = text(.stub(words: 7, last7Days: 7, days: [DayWords(date: today, words: 7)]))
        XCTAssertEqual([first.number, first.unit, first.line], ["7", "words", "Your first words with Aria"])
        let quiet = text(.stub(words: 500, last7Days: 120))
        XCTAssertEqual([quiet.number, quiet.unit, quiet.line], ["120", "words in the last 7 days", nil])
        let away = text(.stub(words: 500))
        XCTAssertEqual([away.number, away.unit, away.line], ["500", "words in all", nil])
    }

    func testAHeadlineTakesTheLine() {
        XCTAssertEqual(text(.stub(words: 500, last7Days: 120, headline: .streak(days: 3))).line, "3 days in a row")
    }

    func testTheTotalIsLeftOutWhenTheWeeksNumberSaysIt() {
        XCTAssertEqual(StatsFact.all(.stub(words: 500, last7Days: 500)), [])
        XCTAssertEqual(StatsFact.all(.stub(words: 500)), [])
        XCTAssertEqual(sentences(.stub(words: 500, last7Days: 120)), ["You’ve spoken 500 words so far"])
    }

    func testFactsWaitForAHundredWords() {
        XCTAssertEqual(StatsFact.all(.stub(words: 99, last7Days: 20)), [])
        XCTAssertEqual(StatsFact.all(.stub(words: 100, last7Days: 20)).count, 1)
    }

    func testOnlyASentenceAboutABookExplainsBooks() {
        let help = { StatsFact.all(.stub(words: $0, last7Days: 20)).first?.help }
        XCTAssertEqual(help(799), "Every word Aria has counted")
        XCTAssertEqual(help(800), "A book is about 80,000 words")
    }

    func testEachFactReadsAsASentence() {
        let dictation = DictationSummary.stub(
            words: 114_632, last7Days: 3_675, estimatedTimeSaved: .seconds(79_000), wordsPerMinute: 142)
        XCTAssertEqual(
            sentences(dictation),
            [
                "You saved 22 hours by speaking", "You speak 2.8× as fast as people type",
                "You’ve spoken 114,632 words enough for 1.4 books",
            ])
    }

    func testOnlySomeoneFasterThanTypingIsToldSo() {
        XCTAssertEqual(sentences(.stub(words: 500, wordsPerMinute: 48)), ["You speak 48 words a minute"])
    }

    func testLengthsRoundToMinutesThenHalfHoursThenHours() {
        let lengths: [(seconds: Int, text: String)] = [
            (29, "Less than a minute"), (30, "1 minute"), (3569, "59 minutes"), (3570, "1 hour"),
            (74 * 60, "1 hour"), (75 * 60, "1.5 hours"), (120 * 60, "2 hours"), (584 * 60, "9.5 hours"),
            (585 * 60, "10 hours"), (630 * 60, "11 hours"),
        ]
        for (seconds, text) in lengths { XCTAssertEqual(Duration.seconds(seconds).roundedText, text) }
    }

    func testABestWeekNeverNamesThisMonthForLastYears() {
        let text = { StatsHeadline.bestWeek(since: .at($0)).text(today: self.today) }
        XCTAssertEqual(text("2026-01-01"), "Your best week since January")
        XCTAssertEqual(text("2025-12-31"), "Your best week in a year")
    }

    func testBooksReadAsAPersonWouldSayThem() {
        let books: [(UInt64, String?)] = [
            (799, nil), (800, "1% of a book"), (79_999, "99% of a book"),
            (80_000, "enough for a book"), (83_999, "enough for a book"),
            (84_000, "enough for 1.1 books"), (159_999, "enough for 2 books"),
        ]
        for (words, text) in books { XCTAssertEqual(DictationSummary.stub(words: words).bookText, text) }
    }
}
