import Foundation

/// A prompt run on a history entry, followed from its chat events until it replies or fails.
struct PromptRun: Equatable {
    enum State: Equatable {
        /// What the assistant is doing, such as `thinking`.
        case running(String)
        case replied(String)
        case failed(Failure)
    }

    struct Failure: Equatable {
        let message: String
        let canRetry: Bool
        /// The daemon already settled what the run was for.
        let isOutdated: Bool

        init(_ message: String) {
            self.message = message
            isOutdated = false
            canRetry = true
        }

        /// A missing prompt, or a missing, empty or unreadable entry, fails
        /// the same way each time.
        init(code: Aria_Daemon_V1_ErrorCode) {
            isOutdated = code == .sessionChanged
            message = PromptRun.message(for: code)
            canRetry = ![.promptMissing, .historyMissing, .historyEntryEmpty, .historyTranscriptUnreadable].contains(
                code)
        }
    }

    static let lost = "Aria lost track of this prompt. Try again."
    static let notFinal = "Aria is still working on this call. Try again once it’s done."
    static let failed = "Aria couldn’t run this prompt. Try again."

    let promptName: String
    /// What the run asked of the assistant, which Try Again runs again. `nil` for a saved result,
    /// which can't be run again from here.
    let source: PromptSource?
    let input: HistoryItem
    private(set) var state = State.running("Starting…")
    private var follow = ChatFollow()

    init(promptName: String, source: PromptSource, input: HistoryItem) {
        self.promptName = promptName
        self.source = source
        self.input = input
    }

    /// A reply saved in `input`'s thread, shown as a run that replied.
    init(saved result: PromptResult, on input: HistoryItem) {
        promptName = result.promptName
        source = nil
        self.input = input
        state = .replied(result.text)
    }

    var ticket: UInt64? { follow.ticket }

    var isRunning: Bool {
        if case .running = state { true } else { false }
    }

    mutating func started(ticket: UInt64) {
        for event in follow.started(ticket: ticket) { take(event) }
    }

    mutating func fail(_ failure: Failure) {
        guard isRunning else { return }
        state = .failed(failure)
    }

    /// `nil` is the stream going away, and the run's reply with it.
    mutating func apply(_ event: Aria_Daemon_V1_ChatEvent?) {
        guard let event else {
            fail(Failure(Self.lost))
            return
        }
        guard follow.admits(event) else { return }
        take(event)
    }

    private mutating func take(_ event: Aria_Daemon_V1_ChatEvent) {
        guard isRunning else { return }
        switch event.stage {
        case .working:
            state = .running(event.step.title(skill: event.skill))
        case .replied:
            state = .replied(event.text)
        case .failed:
            state = .failed(Failure(code: event.errorCode))
        default:
            break
        }
    }

    static func message(for code: Aria_Daemon_V1_ErrorCode) -> String {
        switch code {
        case .assistantSignedOut: "The assistant is signed out. Sign in, then try again."
        case .assistantUnavailable: "The assistant isn’t installed. Choose one in Settings."
        case .assistantChanged: "Your assistant changed, so Aria sent nothing. Try again."
        case .promptUnreadable: "Aria can’t read this prompt’s file. Check it in Settings."
        case .promptMissing: "This prompt was removed. Choose another one."
        case .busy: "Aria is busy. Try again in a moment."
        case .cancelled: "The prompt was canceled."
        case .historyMissing: "This entry is no longer in history."
        case .historyChanged: "Some of the words were deleted meanwhile, so Aria saved nothing. Try again."
        case .historyEntryEmpty: "This entry has no text to run a prompt on."
        case .historyTranscriptUnreadable: "Aria can’t read this whole transcript, so the prompt didn’t run."
        default: failed
        }
    }
}
