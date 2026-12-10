import Foundation

struct PhoneStepPhase: Equatable {
    enum Card: Equatable {
        /// What a phone adds, before pairing is on.
        case pitch
        /// Pairing turning on: the background service restarts.
        case starting
        case code(PairingInvite, expiresAt: Date)
        case paired
        case problem(String)
    }

    /// Pair Your iPhone turns pairing on, so it hides once pairing is on or
    /// turning on.
    enum PairButton: Equatable {
        case hidden
        case disabled
        case enabled
    }

    let card: Card
    let pairButton: PairButton

    /// `canSwitch` is whether phone pairing can turn on or off right now.
    init(
        status: PhonePairing.Status, isTurningOn: Bool, isPaired: Bool, actionError: String?, canSwitch: Bool
    ) {
        if isPaired {
            card = .paired
            pairButton = .hidden
            return
        }
        switch status {
        case .live(let invite, let expiresAt):
            card = .code(invite, expiresAt: expiresAt)
            pairButton = .hidden
        case .restarting:
            card = .starting
            pairButton = .hidden
        case .loading where isTurningOn:
            card = .starting
            pairButton = .hidden
        case .loading:
            card = actionError.map(Card.problem) ?? .pitch
            pairButton = .disabled
        case .relayOff:
            card = actionError.map(Card.problem) ?? .pitch
            pairButton = canSwitch ? .enabled : .disabled
        case .daemonOff:
            card = .problem(actionError ?? PhonePairing.codeWaiting)
            pairButton = canSwitch ? .enabled : .disabled
        // Pairing is on; polling keeps asking for a code.
        case .failed:
            card = .problem(actionError ?? PhonePairing.codeFailure)
            pairButton = .hidden
        }
    }
}
