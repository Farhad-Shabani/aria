import XCTest

@testable import Aria

@MainActor
final class AvailableUpdateTests: XCTestCase {
    private func scratchDefaults() throws -> UserDefaults {
        let suite = UUID().uuidString
        addTeardownBlock { UserDefaults(suiteName: suite)?.removePersistentDomain(forName: suite) }
        return try XCTUnwrap(UserDefaults(suiteName: suite))
    }

    private func reopened(_ defaults: UserDefaults, installed: String) -> AvailableUpdate {
        let update = AvailableUpdate(defaults: defaults)
        update.restore(installed: installed)
        return update
    }

    func testAFoundUpdateStaysAfterReopeningUntilItIsInstalled() throws {
        let defaults = try scratchDefaults()
        AvailableUpdate(defaults: defaults).set("0.10.0")

        XCTAssertEqual(reopened(defaults, installed: "0.9.0").version, "0.10.0")
        XCTAssertNil(reopened(defaults, installed: "0.10.0").version)
        XCTAssertNil(reopened(defaults, installed: "0.9.0").version)
    }

    func testASkippedUpdateStaysGoneAfterReopening() throws {
        let defaults = try scratchDefaults()
        let update = AvailableUpdate(defaults: defaults)
        update.set("0.10.0")
        update.set(nil)

        XCTAssertNil(reopened(defaults, installed: "0.9.0").version)
    }

    private func offer(
        isScheduled: Bool = true, isCritical: Bool = false, installsAutomatically: Bool = false,
        sinceLaunch: Duration = .seconds(3600)
    ) -> UpdateOffer {
        UpdateOffer(
            isScheduled: isScheduled, isCritical: isCritical, installsAutomatically: installsAutomatically,
            sinceLaunch: sinceLaunch)
    }

    func testAScheduledUpdateWaitsInTheMenu() {
        XCTAssertEqual(offer(), .menu)
        XCTAssertEqual(offer(sinceLaunch: .seconds(1)), .menu)
    }

    func testAClickOrAnAutomaticInstallGoesToSparkle() {
        XCTAssertEqual(offer(isScheduled: false), .sparkle)
        XCTAssertEqual(offer(installsAutomatically: true), .sparkle)
    }

    func testACriticalUpdateInterruptsOnlyNearLaunch() {
        XCTAssertEqual(offer(isCritical: true, sinceLaunch: .seconds(1)), .sparkle)
        XCTAssertEqual(offer(isCritical: true), .menu)
    }
}
