import XCTest

@testable import Aria

@MainActor
final class SettingsSearchTests: XCTestCase {
    private let settings = Setting.all(
        values: SettingValues(
            daemon: .init(), transcriptsDir: "/Transcripts"),
        keys: [.stub("wake.enabled", .toggle)])

    func testAQueryMatchesARowTitleIgnoringCase() {
        XCTAssertEqual(
            SettingsSearch.results(for: "MUTE", in: settings),
            [SettingsSearch.Result(pane: .dictation, rows: [.muteWhileRecording])])
    }

    func testAKeywordFindsARowItsTitleDoesNotName() {
        XCTAssertEqual(
            SettingsSearch.results(for: "silence", in: settings),
            [SettingsSearch.Result(pane: .dictation, rows: [.autoStop])])
        XCTAssertEqual(
            SettingsSearch.results(for: "meeting", in: settings),
            [SettingsSearch.Result(pane: .privacy, rows: [.callAlerts, .afterCall])])
        for query in ["Antigravity", "agy"] {
            XCTAssertEqual(
                SettingsSearch.results(for: query, in: settings),
                [SettingsSearch.Result(pane: .general, rows: [.assistant])])
        }
    }

    func testAPaneTitleFindsThePaneAndItsRows() {
        XCTAssertEqual(
            SettingsSearch.results(for: "about", in: settings),
            [SettingsSearch.Result(pane: .about, rows: [.checkForUpdates, .installUpdates])])
        XCTAssertEqual(
            SettingsSearch.results(for: "prompts", in: settings)?.first { $0.pane == .prompts },
            SettingsSearch.Result(pane: .prompts, rows: []))
    }

    func testStatsIsFoundWhileItHasAPage() {
        for query in ["stats", "insights"] {
            XCTAssertEqual(
                SettingsSearch.results(for: query, in: settings + [Setting(.stats)])?.first,
                SettingsSearch.Result(pane: .stats, rows: []))
            XCTAssertNotEqual(SettingsSearch.results(for: query, in: settings)?.first?.pane, .stats)
        }
    }

    func testAKeyOnlyTheFileHoldsIsNotOnAPage() {
        XCTAssertEqual(SettingsSearch.results(for: "wake.enabled", in: settings), [])
    }

    func testABlankQueryIsNoSearch() {
        XCTAssertNil(SettingsSearch.results(for: "  ", in: settings))
    }

    func testAQueryMatchingNothingFindsNoPanes() {
        XCTAssertEqual(SettingsSearch.results(for: "xyz", in: settings), [])
    }

    func testARowThisMacCanNotUseIsNotFound() {
        XCTAssertEqual(SettingsSearch.results(for: "glass", in: settings.filter { $0.row != .glass }), [])
    }

    func testResultsFollowSidebarOrderAndPageOrder() {
        XCTAssertEqual(
            SettingsSearch.results(for: "Recording", in: settings),
            [
                SettingsSearch.Result(
                    pane: .dictation,
                    rows: [.microphone, .muteWhileRecording, .keepMicrophoneOpen, .returnSends, .autoStop]),
                SettingsSearch.Result(pane: .privacy, rows: [.keepAudio]),
            ])
    }
}
