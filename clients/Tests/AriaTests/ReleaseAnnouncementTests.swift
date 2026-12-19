import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class ReleaseAnnouncementTests: XCTestCase {
    private func preferences() throws -> UserDefaults {
        let suite = UUID().uuidString
        addTeardownBlock { UserDefaults(suiteName: suite)?.removePersistentDomain(forName: suite) }
        return try XCTUnwrap(UserDefaults(suiteName: suite))
    }

    private func eligible() -> Aria_Setup_V1_Inspection {
        var inspection = SetupStateTests.freshMac()
        inspection.models[0].label = "Parakeet"
        inspection.models[0].sizeBytes = 802_000_000
        inspection.models[0].legacyBytes = 2_500_000_000
        inspection.models[0].downloadByDefault = false
        inspection.models[0].upgradeAvailable = true
        return inspection
    }

    func testVoiceOverHearsALateNoticeOnceEvenAfterClearingSearch() throws {
        let app = AppDelegate()
        app.announcements = ReleaseAnnouncements(setup: app.setupStatus, defaults: try preferences())
        let controller = app.palette
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        var spoken: [String] = []
        let host = NSHostingView(
            rootView: PaletteCommandsPage(
                controller: controller, systemTranscription: app.systemTranscriptionStatus,
                history: app.history, unsaved: app.unsavedTranscripts, chats: app.chats,
                microphones: controller.microphones, announce: { spoken.append($0) }))
        let window = NSWindow(
            contentRect: NSRect(origin: NSPoint(x: -10000, y: -10000), size: PalettePanel.size),
            styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        window.contentView = host
        window.orderBack(nil)
        host.layoutSubtreeIfNeeded()

        app.setupStatus.show(eligible())
        host.layoutSubtreeIfNeeded()
        let item = try XCTUnwrap(controller.model.headerAnnouncement)
        let message = item.summary
        XCTAssertTrue(spoken.contains(message))

        controller.model.query = "microphone"
        host.layoutSubtreeIfNeeded()
        controller.model.query = ""
        host.layoutSubtreeIfNeeded()
        XCTAssertEqual(spoken.filter { $0 == message }.count, 1)
    }

    func testAnnouncementFollowsTheLocalOfferAndClearsAfterUpgrade() throws {
        let setup = SetupStatus()
        let menu = ReleaseAnnouncements(setup: setup, defaults: try preferences())
        setup.show(SetupStateTests.freshMac())
        XCTAssertNil(menu.unread)

        var inspection = eligible()
        inspection.sttRunsOn = .server
        setup.show(inspection)
        XCTAssertNil(menu.unread)

        inspection.sttRunsOn = .local
        setup.show(inspection)
        let item = try XCTUnwrap(menu.unread)
        XCTAssertEqual(item.destination, .speechModel)
        XCTAssertEqual(item.destination.pane, .dictation)
        XCTAssertTrue(item.detail.contains(ModelSize.text(1_698_000_000)))

        inspection.models[0].files = .complete
        inspection.models[0].upgradeAvailable = false
        setup.show(inspection)
        XCTAssertNil(menu.unread)
    }

    func testDismissingSurvivesRefreshAndRelaunchWithoutHidingTheOffer() throws {
        let defaults = try preferences()
        let setup = SetupStatus()
        setup.show(eligible())
        let menu = ReleaseAnnouncements(setup: setup, defaults: defaults)
        menu.dismiss(try XCTUnwrap(menu.unread))
        XCTAssertNil(menu.unread)
        setup.show(SetupStateTests.freshMac())
        setup.show(eligible())
        XCTAssertNil(menu.unread)
        XCTAssertNil(ReleaseAnnouncements(setup: setup, defaults: defaults).unread)
        XCTAssertNotNil(setup.speechModels.upgrade)

        var other = eligible()
        other.models[0].id = "another-model"
        setup.show(other)
        XCTAssertNotNil(menu.unread, "Dismissing one announcement must not silence a different one")
    }

    func testSearchFindsTheUpgradeAfterDismissalUntilItIsInstalled() throws {
        let app = AppDelegate()
        app.announcements = ReleaseAnnouncements(setup: app.setupStatus, defaults: try preferences())
        let controller = app.palette
        controller.model.reset(prompts: [], isSystemTranscriptionRunning: false)
        var inspection = eligible()
        app.setupStatus.show(inspection)
        let item = try XCTUnwrap(controller.model.headerAnnouncement)
        let action = PaletteCommand.Action.openSettings(.row(.speechModel))
        XCTAssertFalse(controller.model.commands.contains { $0.action == action })
        controller.model.query = "parakeet"
        XCTAssertNil(controller.model.headerAnnouncement)
        XCTAssertEqual(controller.model.commands.map(\.action), [action])

        app.announcements.dismiss(item)
        controller.model.query = ""
        XCTAssertNil(controller.model.headerAnnouncement)
        for query in ["parakeet", "speech model", "upgrade"] {
            controller.model.query = query
            XCTAssertEqual(controller.model.selected?.command?.action, action)
        }

        inspection.models[0].files = .complete
        inspection.models[0].upgradeAvailable = false
        app.setupStatus.show(inspection)
        XCTAssertTrue(controller.model.items.isEmpty)
        XCTAssertNil(controller.model.selected)
    }
}
