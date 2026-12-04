import XCTest

@testable import Aria

@MainActor
final class ModelDownloadTests: XCTestCase {
    @MainActor
    private final class Spy {
        var request: Aria_Setup_V1_DownloadModelRequest?
        var downloaded = 0
    }

    private func download(
        _ fetch:
            @escaping (
                Aria_Setup_V1_DownloadModelRequest, @escaping @Sendable (Aria_Setup_V1_SetupEvent) -> Void
            )
            async throws -> Aria_Setup_V1_DownloadModelSummary
    ) -> ModelDownload {
        ModelDownload(effects: .init(download: fetch), runner: SetupRunner())
    }

    private func eventually(_ condition: () -> Bool) async {
        for _ in 0..<1000 where !condition() { await Task.yield() }
    }

    func testADownloadAsksForItsModelAndReportsItsProgress() async {
        let gate = Gate()
        let spy = Spy()
        let download = download { request, onEvent in
            await MainActor.run { spy.request = request }
            onEvent(.download(received: 50, of: 100))
            await gate.wait()
            return Aria_Setup_V1_DownloadModelSummary()
        }

        download.start("speaker") { spy.downloaded += 1 }
        await gate.reached()
        let halfway = ModelDownload.State.downloading(.init(received: 50, total: 100))
        await eventually { download.state == halfway }

        XCTAssertEqual(download.state, halfway)
        XCTAssertEqual(spy.request?.modelID, "speaker")
        gate.open()
        await eventually { spy.downloaded == 1 }
        XCTAssertEqual(download.state, .idle)
    }

    func testACanceledDownloadGoesBackToItsButton() async {
        let gate = Gate()
        let spy = Spy()
        let download = download { _, _ in
            await gate.wait()
            if Task.isCancelled { throw SetupClientError.cancelled }
            return Aria_Setup_V1_DownloadModelSummary()
        }

        download.start("parakeet") { spy.downloaded += 1 }
        await gate.reached()
        download.cancel()
        gate.open()
        await eventually { !download.isRunning }

        XCTAssertEqual(download.state, .idle)
        XCTAssertEqual(spy.downloaded, 0)
    }

    func testOnlyTheDownloadingModelsRowShowsTheRun() {
        let download = download { _, _ in Aria_Setup_V1_DownloadModelSummary() }

        download.start("parakeet") {}

        XCTAssertEqual(download.state(of: "parakeet"), .downloading(nil))
        XCTAssertEqual(download.state(of: "segmentation"), .idle)
    }

    func testTheRunFinishesUntilItsFollowUpDoes() async {
        let spy = Spy()
        var stateDuringFollowUp: ModelDownload.State?
        let download = download { _, _ in Aria_Setup_V1_DownloadModelSummary() }

        download.start("parakeet") {
            stateDuringFollowUp = download.state
            spy.downloaded += 1
        }
        await eventually { spy.downloaded == 1 }

        XCTAssertEqual(stateDuringFollowUp, .finishing)
        XCTAssertEqual(download.state, .idle)
    }

    func testAFailedDownloadSaysSo() async {
        let spy = Spy()
        let download = download { _, _ in throw SetupClientError.failed("disk full") }

        download.start("parakeet") { spy.downloaded += 1 }
        await eventually { download.state == .failed(ModelDownload.failure("parakeet")) }

        XCTAssertEqual(download.state, .failed(ModelDownload.failure("parakeet")))
        XCTAssertEqual(spy.downloaded, 0)
    }
}
