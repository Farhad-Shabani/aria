import Foundation

/// A change an input asks of the pill's foreground.
enum PillChange: Equatable {
    /// Shows `state` in front, for `run` when it belongs to one.
    case show(PillState, run: RunID?)
    /// Clears the foreground only while `run` still owns it, so text handed
    /// back never ends a refusal that came after its press.
    case clear(ifRun: RunID?)
    /// The stream went away: clears the foreground, whoever owns it.
    case reset
}

/// Picks what the pill shows. One replaceable foreground pill, such as a
/// press stage, a chat reply, a refusal, or a notice, outranks the fallback:
/// the oldest working chat. A foreground pill with a life gets an expiry,
/// which ends that pill and no other.
struct PillPicker {
    struct Foreground: Equatable {
        let state: PillState
        let run: RunID?
    }

    /// When a foreground pill ends, and which one it ends.
    struct Expiry: Equatable {
        fileprivate let show: UInt64
        let life: Duration
    }

    enum Outcome: Equatable {
        /// The foreground stayed, so a running expiry keeps running.
        case unchanged
        /// The foreground changed, so the old expiry is void. `expiry` is the
        /// new pill's, when it has a life.
        case changed(expiry: Expiry?)
    }

    struct Selection: Equatable {
        let state: PillState
        let run: RunID?
        let isForeground: Bool
    }

    private(set) var foreground: Foreground?
    /// Counts foreground changes, so an expiry names the pill it was set for.
    private var shows: UInt64 = 0

    mutating func apply(_ change: PillChange) -> Outcome {
        switch change {
        case .show(let state, let run): return replace(Foreground(state: state, run: run))
        case .clear(let run):
            guard foreground?.run == run else { return .unchanged }
            return replace(nil)
        case .reset: return replace(nil)
        }
    }

    /// Ends the foreground pill `expiry` was set for, if it still shows.
    mutating func expire(_ expiry: Expiry) {
        guard expiry.show == shows else { return }
        foreground = nil
    }

    /// The foreground, or else the fallback. A press is the person's turn; it
    /// outranks whatever an agent is doing. The fallback is built only when
    /// nothing is in front.
    func selected(fallback: @autoclosure () -> (state: PillState, run: RunID)?) -> Selection? {
        if let foreground {
            return Selection(state: foreground.state, run: foreground.run, isForeground: true)
        }
        return fallback().map { Selection(state: $0.state, run: $0.run, isForeground: false) }
    }

    private mutating func replace(_ foreground: Foreground?) -> Outcome {
        shows += 1
        self.foreground = foreground
        return .changed(expiry: foreground?.state.life.map { Expiry(show: shows, life: $0) })
    }
}
