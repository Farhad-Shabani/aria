import XCTest

@testable import Aria

@MainActor
final class StatsStateTests: XCTestCase {
    private final class Daemon {
        private(set) var loads = 0
        private var reports: [Int: CheckedContinuation<StatsReport, any Error>] = [:]
        private var resets: [CheckedContinuation<Void, any Error>] = []

        var effects: StatsState.Effects {
            .init(
                report: {
                    try await withCheckedThrowingContinuation {
                        self.reports[self.loads] = $0
                        self.loads += 1
                    }
                },
                reset: { try await withCheckedThrowingContinuation { self.resets.append($0) } })
        }

        func answer(_ load: Int, _ report: StatsReport) {
            reports.removeValue(forKey: load)?.resume(returning: report)
        }

        @MainActor
        func finishReset(_ result: Result<Void, any Error>) async {
            await eventually { !self.resets.isEmpty }
            guard !resets.isEmpty else { return XCTFail("No reset pending") }
            resets.removeFirst().resume(with: result)
        }

        func hangUp() {
            for report in reports.values { report.resume(throwing: CancellationError()) }
            reports = [:]
        }
    }

    private let daemon = Daemon()
    private lazy var state = StatsState(effects: daemon.effects)
    private var pages: [Task<Void, Never>] = []

    override func tearDown() async throws {
        for page in pages { page.cancel() }
        daemon.hangUp()
    }

    @discardableResult
    private func openPage() -> Task<Void, Never> {
        let page = Task { await state.run() }
        pages.append(page)
        return page
    }

    private func loads(_ count: Int, file: StaticString = #filePath, line: UInt = #line) async {
        await settle()
        XCTAssertEqual(daemon.loads, count, file: file, line: line)
    }

    private func settle() async {
        for _ in 0..<20 { await Task.yield() }
    }

    private func openLoaded() async {
        state.settingChanged(isOn: true, isConfirmedOn: true)
        openPage()
        await eventually { self.daemon.loads == 1 }
        XCTAssertEqual(daemon.loads, 1)
        let report = StatsReport.available(.stub())
        daemon.answer(0, report)
        await eventually { self.state.phase == .loaded(report) }
    }

    func testNothingLoadsUntilAPageOpens() async {
        state.settingChanged(isOn: true, isConfirmedOn: true)
        state.reload()
        await loads(0)
    }

    func testAnOlderAnswerNeverReplacesANewerOne() async {
        await openLoaded()
        state.reload()
        await loads(2)
        state.reload()
        await loads(3)
        daemon.answer(2, .available(.stub(words: 9)))
        await settle()
        daemon.answer(1, .available(.stub(words: 7)))
        await settle()
        XCTAssertEqual(state.phase, .loaded(.available(.stub(words: 9))))
    }

    func testAnAnswerFromBeforeAResetIsDropped() async {
        await openLoaded()
        state.reload()
        await loads(2)
        let reset = Task { await state.reset() }
        await eventually { self.state.isResetting }
        state.reload()
        daemon.answer(1, .available(.stub(words: 7)))
        await loads(2)
        await daemon.finishReset(.success(()))
        await reset.value
        XCTAssertEqual(state.phase, .loading, "The deleted totals still show")
        await loads(3)
        daemon.answer(2, .empty)
        await settle()
        XCTAssertEqual(state.phase, .loaded(.empty))
        XCTAssertNil(state.resetFailure)
    }

    func testALostResetAnswerSaysSoAndLoadsAgain() async {
        await openLoaded()
        let reset = Task { await state.reset() }
        await daemon.finishReset(.failure(DaemonFailure.invalidResponse))
        await reset.value
        await loads(2)
        openPage()
        await loads(3)
        XCTAssertEqual(state.resetFailure, .resetUncertain, "A second page cleared it")
    }

    func testOnlyARefusalProvesAResetDeletedNothing() {
        XCTAssertEqual(StatsFailure(resetting: DaemonFailure.refused(.busy)), .busy)
        XCTAssertEqual(StatsFailure(resetting: DaemonFailure.refused(.unsupported)), .savedByNewerAria)
        XCTAssertEqual(StatsFailure(resetting: DaemonFailure.refused(.statsUnavailable)), .resetUncertain)
        XCTAssertEqual(StatsFailure(resetting: CancellationError()), .resetUncertain)
    }

    func testClosingOneOfTwoPagesKeepsTheOtherLoading() async {
        state.settingChanged(isOn: true, isConfirmedOn: true)
        let first = openPage()
        await loads(1)
        openPage()
        await loads(2)
        first.cancel()
        await settle()
        daemon.answer(1, .available(.stub()))
        await settle()
        XCTAssertEqual(state.phase, .loaded(.available(.stub())))
    }

    func testTurningOffHidesTheNumbersEvenIfALoadIsStillOut() async {
        await openLoaded()
        state.reload()
        await loads(2)
        state.settingChanged(isOn: false, isConfirmedOn: true)
        XCTAssertEqual(state.phase, .loaded(.off(hasTotals: true)))
        daemon.answer(1, .available(.stub(words: 7)))
        state.reload()
        await loads(3)
        daemon.answer(2, .available(.stub(words: 7)))
        await settle()
        XCTAssertEqual(state.phase, .loaded(.off(hasTotals: true)))
        XCTAssertNil(state.grid)
    }

    func testARefusedTurnOffBringsTheNumbersBack() async {
        await openLoaded()
        state.settingChanged(isOn: false, isConfirmedOn: true)
        state.settingChanged(isOn: true, isConfirmedOn: true)
        XCTAssertEqual(state.phase, .loading)
        await loads(2)
        daemon.answer(1, .available(.stub()))
        await settle()
        XCTAssertEqual(state.phase, .loaded(.available(.stub())))
    }

    func testTurningOnShowsAndLoadsNothingUntilTheDaemonHasConfirmedIt() async {
        openPage()
        await loads(1)
        daemon.answer(0, .off(hasTotals: false))
        await settle()
        state.settingChanged(isOn: true, isConfirmedOn: false)
        await loads(1)
        XCTAssertEqual(state.phase, .loaded(.off(hasTotals: false)), "A change that isn’t saved left it loading")
        state.settingChanged(isOn: true, isConfirmedOn: true)
        await loads(2)
    }

    func testAnUnrelatedSettingLoadsNothing() async {
        await openLoaded()
        state.settingChanged(isOn: true, isConfirmedOn: true)
        await loads(1)
    }
}
