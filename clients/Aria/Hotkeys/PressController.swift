import AppKit
import Foundation

/// Runs an ask, or a stored prompt, from a press: a chord, an Aria key
/// combo, or the prompt list. A press only starts the run. The Aria key
/// then stops its recording and cancels it, daemon-side.
@MainActor
final class PressController {
    enum AskFeedback: Equatable {
        case preparing
        case recording(UInt64)
        case ended
        case incompleteRecording
        case failed(DaemonFailure)
        case submissionFailed(AskStartFailure)
    }

    enum PromptFailure: Equatable {
        case incompleteRecording
        case daemon(DaemonFailure)
    }

    enum Operation {
        case ask(
            Chats, target: @MainActor () -> AskTarget?, show: @MainActor () -> Void,
            feedback: @MainActor (AskFeedback) -> Void)
        /// `canRun` is asked before recording, so a prompt that can't run
        /// records nothing. `refused` hears a run that surely never started,
        /// and the recording it was heard from: no chat event reports it.
        case prompt(
            id: String, canRun: @MainActor () -> Bool, started: @MainActor (RunID) -> Void,
            refused: @MainActor (RunID?, PromptFailure) -> Void)
    }

    struct Effects {
        var transcribe:
            (_ projectDirectory: String?, _ onRecording: @escaping @MainActor (UInt64) -> Void) async throws ->
                DictationClient.Outcome
        var runPrompt: (_ text: String, _ promptID: String, _ application: String?) async throws -> UInt64

        static var live: Self {
            .init(
                transcribe: { projectDirectory, onRecording in
                    try await DictationClient.start(
                        stop: .manual, projectDirectory: projectDirectory, timeout: DictationClient.pressTimeout,
                        escapeCancels: true, onRecording: onRecording)
                },
                runPrompt: ChatClient.runPrompt)
        }
    }

    private let operation: Operation
    private let effects: Effects
    private var pressNumber = 0
    private(set) lazy var chord = ChordBinding { [weak self] in self?.press() }
    private var gesture = PressGesture()

    init(events: DaemonEvents, operation: Operation, effects: Effects = .live) {
        self.operation = operation
        self.effects = effects
        // Chats tracks Ask tickets. Only prompts need this subscription.
        guard case .prompt = operation else { return }
        events.onChat { [weak self] chat in
            guard let self else { return }
            guard let chat else {
                gesture.streamLost()
                return
            }
            switch chat.stage {
            case .replied, .failed:
                gesture.ended(ticket: chat.ticket)
            default:
                break
            }
        }
    }

    func press(in application: String? = nil) {
        guard gesture.press() == .record else { return }
        switch operation {
        case .ask(let chats, let target, let show, let feedback):
            pressNumber += 1
            // The user can switch chats before the recording task starts.
            guard let target = target() else {
                gesture.abandon()
                feedback(.failed(.refused(.busy)))
                return
            }
            feedback(.preparing)
            Task { await self.ask(target, in: chats, show: show, feedback: feedback) }
        case .prompt(let id, let canRun, let started, let refused):
            // NSWorkspace can still report Aria just after the palette closes.
            let target = application ?? NSWorkspace.shared.frontmostApplication?.bundleIdentifier
            Task { await self.runPrompt(id: id, in: target, canRun: canRun, started: started, refused: refused) }
        }
    }

    var isBusy: Bool { !gesture.isIdle }

    /// A prompt names no project, so the daemon picks the vocabulary.
    private func runPrompt(
        id: String, in application: String?, canRun: @MainActor () -> Bool,
        started: @escaping @MainActor (RunID) -> Void,
        refused: @MainActor (RunID?, PromptFailure) -> Void
    ) async {
        var recording: RunID?
        let opened: @MainActor (UInt64) -> Void = { id in
            let run = RunID.recording(id)
            recording = run
            started(run)
        }
        guard canRun(),
            let heard = try? await record(
                projectDirectory: nil, opened: opened, incomplete: { refused(recording, .incompleteRecording) })
        else {
            gesture.abandon()
            return
        }
        do {
            let ticket = try await effects.runPrompt(heard.text, id, application)
            started(.ticket(ticket))
            gesture.issued(ticket: ticket)
        } catch {
            gesture.abandon()
            // A run whose call timed out may still start, so only a sure
            // refusal is reported.
            if let failure = error as? DaemonFailure, failure.tookNoEffect { refused(recording, .daemon(failure)) }
        }
    }

    private func ask(
        _ target: AskTarget, in chats: Chats, show: @MainActor () -> Void,
        feedback: @escaping @MainActor (AskFeedback) -> Void
    ) async {
        var outcome = AskFeedback.ended
        defer {
            gesture.abandon()
            feedback(outcome)
        }
        // A late refusal belongs in its chat, not over a newer recording.
        let failed: @MainActor (AskStartFailure) -> Void = { [weak self, pressNumber] failure in
            guard self?.pressNumber == pressNumber else { return }
            feedback(.submissionFailed(failure))
        }
        do {
            let submitted = try await chats.askSpoken(
                target,
                record: { folder in
                    try await record(
                        projectDirectory: folder, opened: { feedback(.recording($0)) },
                        incomplete: { outcome = .incompleteRecording })
                },
                onFailure: failed)
            if submitted { show() }
        } catch {
            guard !(error is CancellationError) else { return }
            let failure = error as? DaemonFailure ?? .other
            switch failure {
            case .cancelled, .refused(.cancelled), .refused(.noSpeech): break
            default: outcome = .failed(failure)
            }
        }
    }

    private func record(
        projectDirectory: String?, opened: @escaping @MainActor (UInt64) -> Void, incomplete: () -> Void
    ) async throws -> DictationClient.Transcript? {
        switch try await effects.transcribe(projectDirectory, opened) {
        case .heard(let transcript):
            return transcript.text.isEmpty ? nil : transcript
        case .incompleteRecording:
            incomplete()
            return nil
        case .stopAccepted:
            return nil
        }
    }
}
