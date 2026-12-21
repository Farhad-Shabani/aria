import AppKit
import SwiftUI

enum PillState: Equatable {
    /// Recording, and once a segment queues, the app its queued words wait
    /// for, until one types.
    case recording(since: Date, waitingFor: StartApp? = nil)
    case transcribing
    case delivering
    case delivered(DeliveryOutcome, words: Int)
    case recordingWarning(RecordingIssue, RecordingOutcome)
    case cancelled
    case undone
    case undoRefused
    /// Focus moved, so typing stopped. Not a failure.
    case interrupted
    /// The app in front has Aria switched off, by name when known.
    case excluded(String?)
    /// Nothing that takes text had focus, so nothing was typed. Not a failure.
    case noTextField
    case noSpeech
    /// A press that failed, in the words the person needs.
    case failed(String)
    case preparingAsk
    /// A chat in flight: its step, such as `reading · +1`, and since when.
    case asking(String, since: Date)
    case replied(copied: Bool)
    case noReply
    /// The person's Return was held back to press after the text, and never
    /// pressed. Keeps the pill it follows.
    indirect case returnDropped(after: PillState?)

    static let returnSkipped = "return skipped"

    enum RecordingOutcome: Equatable {
        case delivered(DeliveryOutcome)
        case failed(reason: String?)
    }

    /// After a prompt's name, before or after its recording.
    static let unreadablePrompt = "file unavailable"

    /// A prompt that ran nothing, named as its run would be.
    static func refused(prompt name: String?, failure: DaemonFailure) -> PillState {
        .refused(prompt: name, reason: failure.promptMessage)
    }

    static func refused(prompt name: String?, reason: String) -> PillState {
        guard let name else { return .failed(reason) }
        return .failed("\(shortened(name)) · \(reason)")
    }

    /// How long the pill stays once the press is over. A live press has no
    /// life of its own: the next event ends it.
    var life: Duration? {
        switch self {
        case .recording, .transcribing, .delivering, .preparingAsk, .asking: return nil
        case .recordingWarning(_, .delivered), .delivered(.copied, _), .delivered(.inHistory, _),
            .delivered(.notTyped, _), .replied(copied: true), .returnDropped:
            return .seconds(4)
        case .delivered, .replied, .undone: return .milliseconds(1200)
        case .cancelled: return .milliseconds(800)
        case .interrupted, .excluded, .noTextField, .undoRefused: return .seconds(2)
        // Long enough to read, and the next press clears it anyway.
        case .noSpeech, .recordingWarning(_, .failed), .failed, .noReply: return .seconds(5)
        }
    }

    var tint: Color {
        switch self {
        case .recording:
            return OverlayStyle.recordingTint
        case .recordingWarning(_, .failed), .failed:
            return OverlayStyle.ink
        case .transcribing, .delivering, .preparingAsk, .asking:
            return OverlayStyle.workingTint
        case .recordingWarning(_, .delivered), .delivered(.inHistory, _), .delivered(.notTyped, _),
            .cancelled, .interrupted, .excluded, .noTextField, .noSpeech, .noReply, .returnDropped, .undoRefused:
            return OverlayStyle.quietTint
        case .delivered, .replied, .undone:
            return OverlayStyle.doneTint
        }
    }

    /// The words beside the mark, or none where the mark says it all. A
    /// prompt's name leads its own run, so a wrong chord shows before
    /// anything is said.
    func label(prompt: String? = nil) -> String? {
        let words = [prompt.map(Self.shortened), detail()].compactMap { $0 }
        return words.isEmpty ? nil : words.joined(separator: " · ")
    }

    /// A name short enough to leave room in the pill for the step and the
    /// clock.
    private static func shortened(_ name: String) -> String {
        let length = 20
        guard name.count > length else { return name }
        return name.prefix(length - 1).trimmingCharacters(in: .whitespaces) + "…"
    }

    private func detail(compact: Bool = false) -> String? {
        switch self {
        // The start app's icon says it all; without one, a word does.
        case .recording(_, let startApp?): return startApp.app == nil ? "waiting" : nil
        case .recording: return nil
        case .transcribing: return "transcribing"
        case .delivering: return "typing"
        case .delivered(let outcome, let count):
            return outcome.label(count == 1 ? "1 word" : "\(count) words")
        case .recordingWarning(let issue, .delivered(let outcome)):
            return outcome.label(issue.label(compact: compact))
        case .recordingWarning(let issue, .failed(let reason)):
            guard let reason else { return issue.label(compact: compact) }
            return "\(reason) · \(issue.label(compact: true))"
        case .cancelled: return "canceled"
        case .undone: return "undone"
        case .undoRefused: return "couldn’t undo"
        case .interrupted: return compact ? "focus moved" : "stopped · focus moved"
        case .excluded(let app): return "off in \(app ?? "this app")"
        case .noTextField: return "no text field"
        case .noSpeech: return "no speech"
        case .failed(let message): return message
        case .preparingAsk: return "starting ask"
        case .asking(let step, _): return step
        case .replied(let copied): return copied ? "copied" : "replied"
        case .noReply: return "no reply"
        case .returnDropped(let after):
            return [after?.compactLabel, Self.returnSkipped].compactMap { $0 }.joined(separator: " · ")
        }
    }

    var compactLabel: String? { detail(compact: true) }

    /// The clock the pill runs, for the states worth timing.
    var since: Date? {
        switch self {
        case .recording(let since, _), .asking(_, let since): return since
        default: return nil
        }
    }

    var isRecording: Bool {
        if case .recording = self { true } else { false }
    }

    var isUndoResult: Bool {
        self == .undone || self == .undoRefused
    }
}

extension RecordingIssue {
    fileprivate func label(compact: Bool) -> String {
        switch self {
        case .gap: compact ? "audio gap" : "words may be missing"
        case .truncated: compact ? "stopped early" : "recording stopped early"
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

    fileprivate func label(_ detail: String) -> String {
        switch self {
        case .copied: "copied · \(detail)"
        case .inHistory: "saved to history · \(detail)"
        case .notTyped: "not typed · \(detail)"
        case .inserted, .unknown: detail
        }
    }
}
