import XCTest

@testable import Aria

final class LaunchTests: XCTestCase {
    func testTheTestsNeverOpenTheRealApp() {
        XCTAssertTrue(Launch.isTestHost, "the scheme in project.yml sets ARIA_TEST_HOST")
    }
}
