import XCTest

@testable import Aria

final class AppsSettingsTests: XCTestCase {
    private let slack = "com.tinyspeck.slackmacgap"

    private func withSlack() -> Aria_Daemon_V1_ApplicationOverrides {
        var apps = Aria_Daemon_V1_ApplicationOverrides()
        ApplicationOverrideEdits.add(slack, to: &apps)
        return apps
    }

    func testAddingAnAppTwiceKeepsOneEntry() {
        var apps = withSlack()

        ApplicationOverrideEdits.add(slack, to: &apps)

        XCTAssertEqual(apps.entries.map(\.applicationID), [slack])
        XCTAssertEqual(ApplicationOverrideEdits.overrides(for: slack, in: apps), Aria_Daemon_V1_DictationOverrides())
    }

    func testRemovingDropsOnlyThatApp() {
        var apps = withSlack()
        ApplicationOverrideEdits.add("com.apple.Notes", to: &apps)

        ApplicationOverrideEdits.remove(slack, from: &apps)

        XCTAssertEqual(apps.entries.map(\.applicationID), ["com.apple.Notes"])
    }

    func testChoosingDefaultClearsTheSetting() {
        var apps = withSlack()
        ApplicationOverrideEdits.setOutput(.insertAndSubmit, for: slack, in: &apps)

        ApplicationOverrideEdits.setOutput(nil, for: slack, in: &apps)

        XCTAssertEqual(ApplicationOverrideEdits.overrides(for: slack, in: apps)?.hasOutputMode, false)
    }

    func testAChoiceMatchingDictationReadsAsDefault() {
        let dictation = Aria_Daemon_V1_OutputMode.insert

        XCTAssertNil(ApplicationOverrideEdits.choice(Optional(dictation), dictation: dictation))
        XCTAssertNil(ApplicationOverrideEdits.choice(nil, dictation: dictation))
        XCTAssertEqual(ApplicationOverrideEdits.choice(.copy, dictation: dictation), .copy)
    }

    func testSwitchingAriaOffKeepsTheAppsSettings() {
        var apps = withSlack()
        ApplicationOverrideEdits.setOutput(.copy, for: slack, in: &apps)

        ApplicationOverrideEdits.setExcluded(true, for: slack, in: &apps)

        XCTAssertTrue(ApplicationOverrideEdits.isExcluded(slack, in: apps))
        XCTAssertEqual(ApplicationOverrideEdits.overrides(for: slack, in: apps)?.outputMode, .copy)
        ApplicationOverrideEdits.setExcluded(false, for: slack, in: &apps)
        XCTAssertFalse(ApplicationOverrideEdits.isExcluded(slack, in: apps))
    }

    func testEditingAnAppNotInTheListChangesNothing() {
        let original = withSlack()
        var apps = original

        ApplicationOverrideEdits.setOutput(.copy, for: "com.apple.Notes", in: &apps)

        XCTAssertEqual(apps, original)
    }

    func testCallAlertsFollowTheSwitchForAllAppsUntilTheAppHasItsOwn() {
        var apps = withSlack()
        func isOn(_ all: Bool) -> Bool {
            ApplicationOverrideEdits.areCallAlertsOn(for: slack, in: apps, otherwise: all)
        }
        XCTAssertTrue(isOn(true))
        XCTAssertFalse(isOn(false))

        ApplicationOverrideEdits.setCallAlerts(true, for: slack, in: &apps)
        XCTAssertTrue(isOn(false))
        ApplicationOverrideEdits.setCallAlerts(false, for: slack, in: &apps)
        XCTAssertFalse(isOn(true))
        ApplicationOverrideEdits.setCallAlerts(nil, for: slack, in: &apps)
        XCTAssertFalse(isOn(false))
    }

    func testAnAppAlwaysSaysWhatItsCallAlertsDo() {
        var apps = withSlack()
        XCTAssertEqual(apps.entries[0].callAlerts, .follow)

        ApplicationOverrideEdits.setCallAlerts(true, for: slack, in: &apps)
        ApplicationOverrideEdits.setCallAlerts(nil, for: slack, in: &apps)

        XCTAssertEqual(apps.entries[0].callAlerts, .follow, "the service keeps what isn’t said")
    }
}
