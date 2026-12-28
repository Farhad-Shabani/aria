import XCTest

@testable import Aria

final class SettingsPaneTests: XCTestCase {
    func testSidebarGroupsListEveryPageOfSettingsOnceInOrder() {
        XCTAssertEqual(
            SettingsPane.sidebarGroups.flatMap { $0 },
            SettingsPane.allCases.filter { ![.stats, .finishSetup].contains($0) })
    }
}
