import Foundation

enum PillChange: Equatable {
    case show(PillState, run: RunID?)
    /// How a chat, a prompt shortcut, or typing from the palette ended. Unlike a press's own
    /// stages, it waits while a press is under way.
    case outcome(PillState, run: RunID?)
    case askNotice(PillState, recording: RunID?)
    /// Ends the press's own pill while `run` still owns it, so text handed
    /// back never ends an outcome that took its place.
    case clear(ifRun: RunID?)
    /// The stream went away. The shortcut's own call can still be running.
    case reset
}

/// Picks what the pill shows. One replaceable foreground pill, such as a
/// press stage, a chat reply, a refusal, or a notice, outranks the fallback:
/// the oldest working chat. An outcome that comes during the person's turn
/// waits until it ends. A foreground pill with a life gets an expiry, which
/// ends that pill and no other.
struct PillPicker {
    struct Foreground: Equatable {
        fileprivate enum Source {
            case press, askNotice, outcome
        }

        let state: PillState
        let run: RunID?
        fileprivate let source: Source
    }

    struct Expiry: Equatable {
        fileprivate let show: UInt64
        let life: Duration
    }

    enum ForegroundChange: Equatable {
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
    private var waiting: [Foreground] = []
    /// The press an undo can still report on, until a new pill replaces its “canceled”. A pill that
    /// waited doesn't count as new. A hold can finish after “canceled” fades.
    private var cancelledRun: RunID?
    /// Counts foreground changes, so an expiry names the pill it was set for.
    private var shows: UInt64 = 0

    mutating func apply(_ change: PillChange) -> ForegroundChange {
        switch change {
        case .show(let state, let run):
            if state.isUndoResult {
                guard let run, run == cancelledRun else { return .unchanged }
                // The undo cuts this outcome short, so it shows again after.
                if let foreground, foreground.source == .outcome { waiting.insert(foreground, at: 0) }
            }
            if case .delivered(.copied, _) = state { forgetCopies() }
            return replace(Foreground(state: state, run: run, source: .press))
        case .outcome(let state, let run):
            let next = Foreground(state: state, run: run, source: .outcome)
            // A pill with no life is the person's turn: a press, or an Ask about to record.
            guard let foreground, foreground.state.life == nil else { return replace(next) }
            if !waiting.contains(next) { waiting.append(next) }
            return .unchanged
        case .askNotice(let state, let recording):
            if let foreground, foreground.state.isRecording, foreground.run != recording { return .unchanged }
            return replace(Foreground(state: state, run: nil, source: .askNotice))
        case .clear(let run):
            guard foreground?.source != .outcome, foreground?.run == run else { return .unchanged }
            return replace(nextWaiting())
        case .reset:
            waiting = []
            guard foreground?.source != .askNotice else { return .unchanged }
            return replace(nil)
        }
    }

    mutating func expire(_ expiry: Expiry) -> ForegroundChange {
        guard expiry.show == shows else { return .unchanged }
        return present(nextWaiting())
    }

    private mutating func nextWaiting() -> Foreground? {
        waiting.isEmpty ? nil : waiting.removeFirst()
    }

    /// A dictation took the clipboard from the replies that wait. A chat's reply still came, but
    /// text from the palette is gone.
    private mutating func forgetCopies() {
        waiting = waiting.compactMap { outcome in
            guard outcome.state == .replied(copied: true) else { return outcome }
            return outcome.run.map { Foreground(state: .replied(copied: false), run: $0, source: .outcome) }
        }
    }

    /// A press is the person's turn; it outranks whatever an agent is doing.
    /// The fallback is built only when nothing is in front.
    func selected(fallback: @autoclosure () -> (state: PillState, run: RunID)?) -> Selection? {
        if let foreground {
            return Selection(state: foreground.state, run: foreground.run, isForeground: true)
        }
        return fallback().map { Selection(state: $0.state, run: $0.run, isForeground: false) }
    }

    private mutating func replace(_ foreground: Foreground?) -> ForegroundChange {
        cancelledRun = foreground?.state == .cancelled ? foreground?.run : nil
        return present(foreground)
    }

    private mutating func present(_ foreground: Foreground?) -> ForegroundChange {
        shows += 1
        self.foreground = foreground
        return .changed(expiry: foreground?.state.life.map { Expiry(show: shows, life: $0) })
    }
}
