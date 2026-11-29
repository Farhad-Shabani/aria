import Foundation

/// The chats in flight, read from the daemon's chat events. The oldest
/// working chat is the pill's fallback, and a chat that ends shows in front.
struct ChatPill: Equatable {
    private var asks: [UInt64: PendingAsk] = [:]

    var count: Int { asks.count }

    /// The oldest working chat, with the count of the rest behind it.
    var fallback: (state: PillState, run: RunID)? {
        guard let oldest = asks.min(by: { $0.key < $1.key })?.value else { return nil }
        var step = oldest.stepLabel
        if count > 1 {
            step += " · +\(count - 1)"
        }
        return (.asking(step, since: oldest.since), .ticket(oldest.ticket))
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
            var ask =
                asks[event.ticket]
                ?? PendingAsk(ticket: event.ticket, step: .thinking, skill: "", since: now)
            ask.step = event.step
            ask.skill = event.skill
            asks[event.ticket] = ask
        case .replied, .failed: asks[event.ticket] = nil
        default: break
        }
    }

    /// What a chat that just ended shows in front, or nothing for one under
    /// way.
    static func ending(_ chat: Aria_Daemon_V1_ChatEvent) -> PillChange? {
        PillState(ended: chat).map { .show($0, run: .ticket(chat.ticket)) }
    }

    /// What a reply's delivery shows in front: a reply copied instead of
    /// typed, or one that couldn't type. A typed reply shows nothing.
    static func delivered(_ outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) -> PillChange? {
        switch outcome {
        case .success(.copied): .show(.replied(copied: true), run: nil)
        case .success: nil
        case .failure: .show(.failed("couldn’t type"), run: nil)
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
    /// What a prompt that ran nothing says after its name.
    var promptMessage: String {
        guard case .refused(let code) = self else { return "couldn’t run" }
        return code.askMessage ?? "couldn’t run"
    }
}

extension Aria_Daemon_V1_ErrorCode {
    /// What a failed chat says when the person can fix the cause.
    fileprivate var askMessage: String? {
        switch self {
        case .assistantSignedOut: return "assistant signed out"
        case .assistantUnavailable: return "assistant not installed"
        case .promptUnreadable: return PillState.unreadablePrompt
        case .promptMissing: return "prompt not found"
        default: return nil
        }
    }
}
