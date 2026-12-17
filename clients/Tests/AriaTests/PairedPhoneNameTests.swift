import XCTest

@testable import Aria

final class PairedPhoneNameTests: XCTestCase {
    func testAKnownModelReadsAsMacOSNamesIt() {
        XCTAssertEqual(Self.phone("iPhone11,2").name, "iPhone XS")
    }

    func testAnUnknownOrMissingModelReadsAsIPhone() {
        XCTAssertEqual(Self.phone("iPhone99,9").name, "iPhone")
        XCTAssertEqual(Self.phone(nil).name, "iPhone")
    }

    func testAKnownWatchModelReadsAsMacOSNamesIt() {
        XCTAssertEqual(Self.watch("Watch7,3").name, "Apple Watch Series 9")
    }

    func testAWatchModelThatIsUnknownMissingOrNotAWatchReadsAsAppleWatch() {
        XCTAssertEqual(Self.watch("Watch99,9").name, "Apple Watch")
        XCTAssertEqual(Self.watch(nil).name, "Apple Watch")
        XCTAssertEqual(Self.watch("iPhone11,2").name, "Apple Watch")
    }

    private static func phone(_ hardwareModel: String?) -> PairedPhone {
        PairedPhone(fingerprint: Data(count: 32), hardwareModel: hardwareModel, pairedAt: nil, watch: nil)
    }

    private static func watch(_ hardwareModel: String?) -> PairedWatch {
        PairedWatch(fingerprint: Data(count: 32), hardwareModel: hardwareModel, pairedAt: nil)
    }
}
