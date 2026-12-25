import Foundation

struct ChatPill: Equatable {
    private struct PendingAsk: Equatable {
        let step: Aria_Daemon_V1_ChatStep
        let skill: String
        let since: Date
    }

    private var asks: [UInt64: PendingAsk] = [:]

    var count: Int { asks.count }

    var fallback: (state: PillState, run: RunID)? {
        guard let (ticket, oldest) = asks.min(by: { $0.key < $1.key }) else { return nil }
        var step = oldest.step.label(skill: oldest.skill)
        if count > 1 {
            step += " · +\(count - 1)"
        }
        return (.asking(step, since: oldest.since), .ticket(ticket))
    }

    /// Drops an ask that something else shows from here on.
    mutating func forget(_ ticket: UInt64) {
        asks[ticket] = nil
    }

    /// `nil` is the stream going away, and every ask with it.
    mutating func apply(_ event: Aria_Daemon_V1_ChatEvent?, now: Date = Date()) {
        guard let event else {
            asks = [:]
            return
        }
        switch event.stage {
        case .working:
            asks[event.ticket] = PendingAsk(
                step: event.step, skill: event.skill, since: asks[event.ticket]?.since ?? now)
        case .replied, .failed: asks[event.ticket] = nil
        default: break
        }
    }

    static func ending(_ chat: Aria_Daemon_V1_ChatEvent) -> PillChange? {
        PillState(ended: chat).map { .outcome($0, run: .ticket(chat.ticket)) }
    }

    static func delivered(_ outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) -> PillChange? {
        switch outcome {
        case .success(.copied): .outcome(.replied(copied: true), run: nil)
        case .success: nil
        case .failure: .outcome(.failed("couldn’t type"), run: nil)
        }
    }
}

extension PillState {
    /// The pill for a chat that just ended, or nothing for one under way.
    init?(ended event: Aria_Daemon_V1_ChatEvent) {
        switch event.stage {
        case .replied: self = .replied(copied: event.copied)
        case .failed: self = event.errorCode.askMessage.map(PillState.failed) ?? .noReply
        default: return nil
        }
    }
}

extension DaemonFailure {
    var promptMessage: String {
        guard case .refused(let code) = self else { return "couldn’t run" }
        return code.askMessage ?? "couldn’t run"
    }
}

extension Aria_Daemon_V1_ErrorCode {
    /// What a failed chat says when the person can fix the cause.
    fileprivate var askMessage: String? {
        switch self {
        case .assistantSignedOut, .assistantUnavailable: return AskStartFailure(.refused(self)).label
        case .promptUnreadable: return PillState.unreadablePrompt
        case .promptMissing: return "prompt not found"
        default: return nil
        }
    }
}
