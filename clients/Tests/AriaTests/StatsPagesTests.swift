import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class StatsPagesTests: XCTestCase {
    private func actions(_ phase: StatsState.Phase) -> [PaletteAction.Kind] {
        var model = PaletteModel()
        model.show(.stats)
        return PaletteActions(model: model, stats: phase).all.map(\.kind)
    }

    func testTheSearchBarOffersWhatEachStateNeeds() {
        let open = PaletteAction.Kind.openSettings(.pane(.stats))
        let setting = PaletteAction.Kind.openSettings(.row(.keepUsageStats))
        XCTAssertEqual(actions(.loading), [open])
        XCTAssertEqual(actions(.loaded(.available(.stub()))), [open])
        XCTAssertEqual(actions(.loaded(.off(hasTotals: true))), [setting, .turnOnStats])
        XCTAssertEqual(actions(.loaded(.empty)), [setting])
        XCTAssertEqual(actions(.failed(.offline)), [open, .reloadStats])
    }

    func testTypingStatsListsThePageAndNotTheSwitch() {
        let controller = PaletteController.stub()
        controller.model.query = "stats"
        XCTAssertFalse(controller.model.commands.contains(.stats), "An older daemon has no stats")
        controller.model.replace(offersStats: true)
        XCTAssertEqual(controller.model.commands.first, .stats)
        XCTAssertFalse(controller.model.commands.contains { $0.title == SettingsRow.keepUsageStats.title })
        controller.model.query = "insights"
        XCTAssertEqual(controller.model.commands.first, .stats, "What other apps call this page")
    }

    func testAnOlderDaemonClosesThePage() {
        var model = PaletteModel()
        model.replace(offersStats: true)
        model.show(.stats)
        model.replace(offersStats: false)
        XCTAssertEqual(model.page, .commands)
    }

    func testTheKeysOpenSettingsAndGoBack() {
        var opened: SettingsPaneRequest.Destination?
        let controller = PaletteController.stub(openSettings: { opened = $0 })
        controller.run(.stats)
        XCTAssertEqual(controller.model.page, .stats)
        XCTAssertTrue(controller.press(Self.key("\u{1B}", [], code: 53)))
        XCTAssertEqual(controller.model.page, .commands)
        controller.run(.stats)
        XCTAssertTrue(controller.press(Self.key(",", .command)))
        XCTAssertEqual(opened, .pane(.stats))
    }

    func testTheSearchBarTurnsStatsOn() async {
        let transport = FakeSettingsTransport()
        transport.snapshots = [.with { $0.settings.statsEnabled = false }]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        let store = AllSettings.stub()
        store.track(settings)
        let stats = StatsState(effects: .init(report: { .off(hasTotals: false) }, reset: {}))
        stats.settingChanged(isOn: true, isConfirmedOn: true)
        stats.settingChanged(isOn: false, isConfirmedOn: false)
        let controller = PaletteController.stub(allSettings: store, stats: stats)
        controller.run(.stats)
        XCTAssertTrue(controller.press(Self.key("\r", .command)))
        await eventually { transport.sentUpdates.count == 1 }
        XCTAssertEqual(transport.sentUpdates.first?.patch.statsEnabled, true)
    }

    func testAPendingEditDoesNotMakeAnOlderDaemonOfferStats() async {
        let transport = FakeSettingsTransport()
        transport.snapshots = [.init()]
        let settings = DaemonSettings(transport: transport)
        await settings.sync()
        await settings.set { $0.statsEnabled = true }
        XCTAssertEqual(settings.snapshot?.hasStatsEnabled, true)
        let store = AllSettings.stub()
        store.track(settings)
        XCTAssertFalse(store.offersStats)
        XCTAssertNil(store.control(.keepUsageStats))
    }
}
