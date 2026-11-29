import AppKit
import SwiftUI

enum PillState: Equatable {
    /// Recording, and once a segment queues, the app its queued words wait
    /// for, until one types.
    case recording(since: Date, waitingFor: StartApp? = nil)
    case transcribing
    case delivering
    /// The press delivered: where, and how many words.
    case delivered(DeliveryOutcome, words: Int)
    case cancelled
    /// Focus moved, so typing stopped. Not a failure.
    case interrupted
    /// The app in front has Aria switched off, by name when known.
    case excluded(String?)
    /// Nothing that takes text had focus, so nothing was typed. Not a failure.
    case noTextField
    /// A press that failed, in the words the person needs.
    case failed(String)
    /// A chat in flight: its step, such as `reading · +1`, and since when.
    case asking(String, since: Date)
    case replied(copied: Bool)
    case noReply
    /// The person's Return was held back to press after the text, and never
    /// pressed. Keeps the pill it follows.
    indirect case returnDropped(after: PillState?)

    /// After a prompt's name, before or after its recording.
    static let unreadablePrompt = "file unavailable"

    /// A prompt that ran nothing, named as its run would be.
    static func refused(prompt name: String?, failure: DaemonFailure) -> PillState {
        .failed([name.map(shortened), failure.promptMessage].compactMap { $0 }.joined(separator: " · "))
    }

    /// The pill for a chat that just ended, or nothing for one under way.
    init?(ended event: Aria_Daemon_V1_ChatEvent) {
        switch event.stage {
        case .replied: self = .replied(copied: event.copied)
        case .failed: self = event.errorCode.askMessage.map(PillState.failed) ?? .noReply
        default: return nil
        }
    }

    init?(asks: AsksInFlight) {
        guard let oldest = asks.oldest else { return nil }
        var step = oldest.stepLabel
        if asks.count > 1 {
            step += " · +\(asks.count - 1)"
        }
        self = .asking(step, since: oldest.since)
    }

    /// How long the pill stays once the press is over. A live press has no
    /// life of its own: the next event ends it.
    var life: Duration? {
        switch self {
        case .recording, .transcribing, .delivering, .asking: return nil
        // Words that missed the field leave the user something to do, so
        // their notice stays to be read.
        case .delivered(.copied, _), .delivered(.inHistory, _), .delivered(.notTyped, _),
            .replied(copied: true), .returnDropped:
            return .seconds(4)
        case .delivered, .replied: return .milliseconds(1200)
        case .cancelled: return .milliseconds(800)
        case .interrupted, .excluded, .noTextField: return .seconds(2)
        // Long enough to read, and the next press clears it anyway.
        case .failed, .noReply: return .seconds(5)
        }
    }

    var tint: Color {
        switch self {
        case .recording, .cancelled, .failed, .noReply:
            return OverlayStyle.alertTint
        case .transcribing, .delivering, .asking:
            return OverlayStyle.workingTint
        // Words that never reached the field get no success color.
        case .delivered(.inHistory, _), .delivered(.notTyped, _), .interrupted, .excluded, .noTextField,
            .returnDropped:
            return OverlayStyle.quietTint
        case .delivered, .replied:
            return OverlayStyle.doneTint
        }
    }

    var motion: Motion {
        switch self {
        case .asking, .delivering: return .breathe
        case .recording, .transcribing, .delivered, .cancelled, .interrupted, .excluded, .noTextField, .failed,
            .replied, .noReply, .returnDropped:
            return .still
        }
    }

    /// The words beside the mark, or none where the mark says it all. A
    /// prompt's name leads its own run, so a wrong chord shows before
    /// anything is said.
    func label(prompt: String? = nil) -> String? {
        let words = [prompt.map(Self.shortened), detail].compactMap { $0 }
        return words.isEmpty ? nil : words.joined(separator: " · ")
    }

    /// A name short enough to leave room in the pill for the step and the
    /// clock.
    private static func shortened(_ name: String) -> String {
        let length = 20
        guard name.count > length else { return name }
        return name.prefix(length - 1).trimmingCharacters(in: .whitespaces) + "…"
    }

    private var detail: String? {
        switch self {
        // The start app's icon says it all; without one, a word does.
        case .recording(_, let startApp?): return startApp.app == nil ? "waiting" : nil
        case .recording: return nil
        case .transcribing: return "transcribing"
        case .delivering: return "typing"
        case .delivered(let outcome, let words):
            let count = words == 1 ? "1 word" : "\(words) words"
            switch outcome {
            case .copied: return "copied · \(count)"
            case .inHistory: return "saved to history · \(count)"
            case .notTyped: return "not typed · \(count)"
            case .inserted, .unknown: return count
            }
        case .cancelled: return "canceled"
        case .interrupted: return "stopped · focus moved"
        case .excluded(let app): return "off in \(app ?? "this app")"
        case .noTextField: return "no text field"
        case .failed(let message): return message
        case .asking(let step, _): return step
        case .replied(let copied): return copied ? "copied" : "replied"
        case .noReply: return "no reply"
        case .returnDropped(let after):
            return [after?.detail, "return not sent"].compactMap { $0 }.joined(separator: " · ")
        }
    }

    /// The clock the pill runs, for the states worth timing.
    var since: Date? {
        switch self {
        case .recording(let since, _), .asking(_, let since): return since
        default: return nil
        }
    }
}

/// The app a press started in, which its queued words wait for. An app
/// without a bundle ID has no icon to show, so the pill says "waiting".
struct StartApp: Equatable {
    let app: InstalledApp?
}

extension StartApp {
    /// Looks the app up as the press starts, so drawing the pill reads no
    /// files.
    @MainActor
    init(bundleID: String?) {
        self.init(app: bundleID.map(InstalledApp.lookUp))
    }
}

/// Where delivered text went. Mirrors the daemon's own
/// `DeliveryOutcome`.
enum DeliveryOutcome: Equatable {
    case inserted
    case copied
    /// Never typed: the press ended away from its field. History keeps it.
    case inHistory
    /// Never typed, and history saving is off.
    case notTyped
    /// A press that asked only for its text, or a daemon too old to say.
    case unknown

}

extension DaemonFailure {
    fileprivate var promptMessage: String {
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

enum Motion: Equatable {
    case breathe
    case still

    var scale: CGFloat {
        switch self {
        case .breathe: return 1.25
        case .still: return 1
        }
    }

    var animation: Animation? {
        switch self {
        case .breathe: return .easeInOut(duration: 1.4).repeatForever()
        case .still: return nil
        }
    }
}
