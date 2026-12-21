import XCTest

@testable import Aria

@MainActor
final class SettingsSearchTests: XCTestCase {
    func testAQueryMatchesARowTitleIgnoringCase() {
        XCTAssertEqual(
            SettingsSearch.results(for: "MUTE"),
            [SettingsSearch.Result(pane: .dictation, rows: [.muteWhileRecording])])
    }

    func testAKeywordFindsARowItsTitleDoesNotName() {
        XCTAssertEqual(
            SettingsSearch.results(for: "silence"),
            [SettingsSearch.Result(pane: .dictation, rows: [.autoStop])])
        for query in ["Antigravity", "agy"] {
            XCTAssertEqual(
                SettingsSearch.results(for: query),
                [SettingsSearch.Result(pane: .general, rows: [.assistant])])
        }
    }

    func testAPaneTitleMatchListsThatPaneWithNoRows() {
        XCTAssertEqual(
            SettingsSearch.results(for: "about"),
            [SettingsSearch.Result(pane: .about, rows: [])])
    }

    func testABlankQueryIsNoSearch() {
        XCTAssertNil(SettingsSearch.results(for: "  "))
    }

    func testAQueryMatchingNothingFindsNoPanes() {
        XCTAssertEqual(SettingsSearch.results(for: "xyz"), [])
    }

    func testARowThisMacCanNotUseIsNotFound() {
        XCTAssertEqual(SettingsSearch.results(for: "glass", isAvailable: { $0 != .glassStatusPill }), [])
    }

    func testResultsFollowSidebarOrderAndPageOrder() {
        XCTAssertEqual(
            SettingsSearch.results(for: "Recording"),
            [
                SettingsSearch.Result(
                    pane: .dictation,
                    rows: [.microphone, .muteWhileRecording, .keepMicrophoneOpen, .returnSends, .autoStop]),
                SettingsSearch.Result(pane: .privacy, rows: [.keepAudio]),
            ])
    }
}
