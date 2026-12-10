import XCTest

@testable import Aria

final class PhoneStepPhaseTests: XCTestCase {
    private let invite = PairingInvite(instanceName: "Mac", code: "123456", fingerprint: Data([1]))
    private let expires = Date(timeIntervalSince1970: 1_000)

    private func phase(
        _ status: PhonePairing.Status, turningOn: Bool = false, paired: Bool = false, error: String? = nil,
        canSwitch: Bool = true
    ) -> PhoneStepPhase {
        PhoneStepPhase(
            status: status, isTurningOn: turningOn, isPaired: paired, actionError: error, canSwitch: canSwitch)
    }

    func testPairingOffPitchesThePhoneAndTurningItOnShowsTheWait() {
        XCTAssertEqual(phase(.relayOff).card, .pitch)
        XCTAssertEqual(phase(.relayOff).pairButton, .enabled)
        XCTAssertEqual(phase(.loading).card, .pitch)
        XCTAssertEqual(phase(.loading).pairButton, .disabled, "pairing can't switch until the first poll")
        XCTAssertEqual(phase(.loading, turningOn: true).card, .starting, "the poll after the restart is still the wait")
        XCTAssertEqual(phase(.restarting).card, .starting)
        XCTAssertEqual(phase(.restarting).pairButton, .hidden)
    }

    func testALiveCodeShowsUntilAPhonePairs() {
        XCTAssertEqual(phase(.live(invite, expiresAt: expires)).card, .code(invite, expiresAt: expires))
        XCTAssertEqual(
            phase(.live(invite, expiresAt: expires), error: "Aria couldn’t revoke.").card,
            .code(invite, expiresAt: expires), "an error from another page doesn't hide the code")
        XCTAssertEqual(phase(.live(invite, expiresAt: expires), paired: true).card, .paired)
        XCTAssertEqual(phase(.live(invite, expiresAt: expires)).pairButton, .hidden)
    }

    func testProblemsSayWhatWentWrongAndOfferPairingOnlyWhereItHelps() {
        XCTAssertEqual(phase(.relayOff, error: "Try again.").card, .problem("Try again."))
        XCTAssertEqual(phase(.relayOff, error: "Try again.", canSwitch: false).pairButton, .disabled)
        XCTAssertEqual(phase(.daemonOff, canSwitch: false).card, .problem(PhonePairing.codeWaiting))
        XCTAssertEqual(
            phase(.daemonOff, canSwitch: false).pairButton, .disabled, "phone pairing decides when it can turn on")
        XCTAssertEqual(phase(.failed, canSwitch: false).card, .problem(PhonePairing.codeFailure))
        XCTAssertEqual(phase(.failed, canSwitch: false).pairButton, .hidden, "pairing is already on")
    }
}
