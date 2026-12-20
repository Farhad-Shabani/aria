import AppKit
import Foundation

/// Runs an ask, or a stored prompt, from a press: a chord, an Aria key
/// combo, or the prompt list. A press only starts the run. The Aria key
/// then stops its recording and cancels it, daemon-side.
@MainActor
final class PressController {
    enum AskFeedback: Equatable {
        case preparing
        case ended
        case failed(DaemonFailure)
        case submissionFailed(AskStartFailure)
    }

    enum Operation {
        case ask(
            Chats, target: @MainActor () -> AskTarget?, show: @MainActor () -> Void,
            feedback: @MainActor (AskFeedback) -> Void)
        /// `canRun` is asked before recording, so a prompt that can't run
        /// records nothing. `refused` hears a run that surely never started,
        /// and the recording it was heard from: no chat event reports it.
        case prompt(id: String, canRun: @MainActor () -> Bool, refused: @MainActor (RunID?, DaemonFailure) -> Void)
    }

    struct Effects {
        var transcribe:
            (_ projectDirectory: String?, _ onRecording: @escaping @MainActor (UInt64) -> Void) async throws ->
                DictationClient.Transcript?
        var resolve: () async throws -> ChatTarget
        var runPrompt: (_ text: String, _ promptID: String, _ application: String?) async throws -> UInt64

        static var live: Self {
            .init(
                transcribe: PressClient.transcribe,
                resolve: ChatClient.resolve,
                runPrompt: PressClient.runPrompt)
        }
    }

    private let operation: Operation
    private let effects: Effects
    private var pressNumber = 0
    /// Hears the recording and ticket IDs, so the pill can name the run.
    private let started: @MainActor (RunID) -> Void
    private(set) lazy var chord = ChordBinding { [weak self] in self?.press() }
    private var gesture = PressGesture()
    /// The recording the last press opened, which a refusal names.
    private var recording: RunID?

    /// A chat ends on the event stream, not on the call that started it: a
    /// reply, a failure, or the daemon's own cancel.
    init(
        events: DaemonEvents,
        operation: Operation,
        effects: Effects = .live,
        started: @escaping @MainActor (RunID) -> Void = { _ in }
    ) {
        self.operation = operation
        self.effects = effects
        self.started = started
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
        recording = nil
        switch operation {
        case .ask(let chats, let target, let show, let feedback):
            pressNumber += 1
            // The chat on screen at press time is the one the person asks into.
            guard let target = target() else {
                gesture.abandon()
                feedback(.failed(.refused(.busy)))
                return
            }
            feedback(.preparing)
            Task { await self.ask(target, in: chats, show: show, feedback: feedback) }
        case .prompt(let id, let canRun, let refused):
            // NSWorkspace can still report Aria just after the palette closes.
            let target = application ?? NSWorkspace.shared.frontmostApplication?.bundleIdentifier
            Task { await self.runPrompt(id: id, in: target, canRun: canRun, refused: refused) }
        }
    }

    var isBusy: Bool { !gesture.isIdle }

    /// A prompt names no project, so the daemon picks the vocabulary.
    private func runPrompt(
        id: String, in application: String?, canRun: @MainActor () -> Bool,
        refused: @MainActor (RunID?, DaemonFailure) -> Void
    ) async {
        guard canRun(), let heard = try? await record(projectDirectory: nil) else {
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
            if let failure = error as? DaemonFailure, failure.tookNoEffect { refused(recording, failure) }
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
            switch target {
            case .new:
                let chat = try await effects.resolve()
                guard let heard = try await record(projectDirectory: chat.workdir) else { return }
                chats.startNew(heard.text, at: chat, input: .spoken(ownVoice: heard.ownVoice, failed: failed))
            case .followUp(let chat):
                let folder = chats.shown.flatMap { $0.key == chat ? $0.folder : nil }
                chats.recording = chat
                defer { chats.recording = nil }
                guard let heard = try await record(projectDirectory: folder) else { return }
                // A rename during recording moves `recording` to the new name.
                chats.followUp(
                    heard.text, in: chats.recording ?? chat, folder: folder,
                    input: .spoken(ownVoice: heard.ownVoice, failed: failed))
            }
            show()
        } catch {
            guard !(error is CancellationError) else { return }
            let failure = error as? DaemonFailure ?? .other
            switch failure {
            case .cancelled, .refused(.cancelled), .refused(.noSpeech): break
            default: outcome = .failed(failure)
            }
        }
    }

    private func record(projectDirectory: String?) async throws -> DictationClient.Transcript? {
        let heard = try await effects.transcribe(projectDirectory) { [weak self] id in
            self?.recording = .recording(id)
            self?.started(.recording(id))
        }
        guard let heard, !heard.text.isEmpty else { return nil }
        return heard
    }
}
