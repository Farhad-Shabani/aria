import XCTest

@testable import Aria

final class StatsReportTests: XCTestCase {
    private func response(
        _ edit: (inout Aria_Daemon_V1_StatsSummary) -> Void
    ) -> Aria_Daemon_V1_GetStatsResponse {
        .with {
            $0.summary = .with { summary in
                summary.today = "2026-12-27"
                edit(&summary)
            }
        }
    }

    func testOnlyARealDateIsACalendarDay() {
        XCTAssertNotNil(CalendarDay("2028-02-29"))
        for text in ["2026-02-29", "2026-13-01", "2026-1-1", "2026-12-27T00:00", "", "+026-12-27"] {
            XCTAssertNil(CalendarDay(text), text)
        }
    }

    func testAnUnsetNumberIsAbsentAndNotZero() throws {
        let report = try StatsReport(response { $0.dictation.words = 5 })
        XCTAssertEqual(report, .available(.stub(words: 5)))
    }

    func testAHeadlineFromANewerDaemonIsLeftOut() throws {
        guard
            case .available(let summary) = try StatsReport(response { $0.dictation.headline = .init() })
        else { return XCTFail("The summary was lost") }
        XCTAssertNil(summary.dictation?.headline)
    }

    func testAMalformedReportIsRefused() {
        let malformed: [(inout Aria_Daemon_V1_StatsSummary) -> Void] = [
            { $0.today = "today" },
            { $0.transcribedDuration.seconds = -1 },
            { $0.dictation.estimatedTimeSaved.seconds = -1 },
            { $0.dictation.days = [.with { $0.date = "2026-02-30" }] },
            { summary in
                summary.dictation.days = ["2026-12-26", "2026-12-25"].map { date in .with { $0.date = date } }
            },
        ]
        for edit in malformed { XCTAssertThrowsError(try StatsReport(response(edit))) }
        XCTAssertThrowsError(try StatsReport(.init()), "No state")
    }
}
