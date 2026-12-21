import AppKit
import Combine

/// Shows the status pill while a press or a chat is in flight, and tells
/// the menu bar what it would show.
@MainActor
final class StatusController: ObservableObject {
    static let enabledKey = "statusPillEnabled"
    static let isEnabledByDefault = true

    /// What the pill would show, for the menu bar, even with the pill turned off.
    @Published private(set) var live: PillState?
    @Published private(set) var askFailure: AskStartFailure?

    private let events: DaemonEvents
    private let effects: Effects
    /// Tickets something else shows.
    var skips: @MainActor (UInt64) -> Bool = { _ in false }
    private var picker = PillPicker()
    private var press = PressPill()
    private var chats = ChatPill()
    private var runsChange: AnyCancellable?
    private var refusalsChange: AnyCancellable?
    private var shown: Pill?
    /// The microphone, as of the last level the daemon sent. The ribbon
    /// reads it every frame, so a new level needs no redraw of the pill.
    private let level = LiveLevel()
    private var expiry: AnyCancellable?

    /// Shares the caption's stream: one subscription feeds every overlay.
    init(events: DaemonEvents, effects: Effects) {
        self.events = events
        self.effects = effects
    }

    /// The caller starts the stream once every overlay has registered.
    func start() {
        UserDefaults.standard.register(defaults: [Self.enabledKey: Self.isEnabledByDefault])
        events.onDictation { [weak self] event in
            self?.receive(event)
        }
        events.onChat { [weak self] chat in
            self?.receive(chat)
        }
        events.onLevel { [weak self] level in
            self?.level.value = level
        }
        // A chord learns its recording and ticket on its own call, which can
        // land after the event that opened them, so a late name redraws.
        runsChange = effects.promptRunsChanged.sink { [weak self] in
            MainActor.assumeIsolated { self?.render() }
        }
        refusalsChange = effects.refusals.sink { [weak self] refusal in
            MainActor.assumeIsolated {
                switch refusal.failure {
                case .daemon(let failure):
                    self?.apply(.show(.refused(prompt: refusal.prompt, failure: failure), run: nil))
                case .incompleteRecording:
                    self?.notSent(recording: refusal.recording, prompt: refusal.prompt ?? "Prompt")
                }
            }
        }
        NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.render() }
        }
    }

    /// From the event stream, which sends nil whenever it carries nothing.
    func receive(_ event: Aria_Daemon_V1_DictationEvent?) {
        apply(
            press.apply(
                event, foreground: picker.foreground, now: effects.now(), promptName: effects.promptName,
                frontmostApp: effects.frontmostApp))
    }

    /// From the event stream, which sends nil whenever it carries nothing.
    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) {
        // Events can come before the owner learns its ticket, so the chat may already be in
        // flight here. It ends now, since its reply is skipped.
        if let chat, skips(chat.ticket) {
            chats.forget(chat.ticket)
            render()
            return
        }
        if let chat, let ended = ChatPill.ending(chat) { apply(ended) }
        chats.apply(chat, now: effects.now())
        render()
    }

    /// A pill that ended keeps its place for its own lifetime, then lets go.
    /// A change that leaves the foreground alone leaves its expiry running.
    private func apply(_ change: PillChange?) {
        // The microphone, voice or Ask glow can change without replacing the foreground.
        guard let change else { return render() }
        guard case .changed(let next) = picker.apply(change) else { return }
        expiry?.cancel()
        expiry = nil
        render()
        guard let next else { return }
        expiry = effects.schedule(next.life) { [weak self] in
            self?.picker.expire(next)
            self?.render()
        }
    }

    private func render() {
        let selection = picker.selected(fallback: chats.fallback)
        let live = selection?.state
        if self.live != live { self.live = live }
        let prompt = selection?.run.flatMap(effects.promptName)
        let wanted = effects.isEnabled() ? selection.map { Pill($0, press: press, prompt: prompt) } : nil
        guard wanted != shown else { return }
        // VoiceOver can't see the faint wave, so it hears the hint once.
        if wanted?.isTooQuiet == true, shown?.isTooQuiet != true {
            effects.announce(Pill.tooQuiet, .high)
        }
        if let wanted, wanted.state != shown?.state {
            switch wanted.state {
            case .recordingWarning, .undone, .undoRefused:
                if let label = wanted.label { effects.announce(label, .high) }
            case .returnDropped:
                // Let VoiceOver finish the warning that preceded Return.
                effects.announce(PillState.returnSkipped, .low)
            default: break
            }
        }
        shown = wanted
        // A new press starts from silence rather than the last one's level.
        if case .recording = wanted?.state { level.value = 0 }
        effects.draw(wanted, level)
    }

    func noteDelivery(_ outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) {
        if let change = ChatPill.delivered(outcome) { apply(change) }
    }

    func askFeedback(_ feedback: PressController.AskFeedback) {
        switch feedback {
        case .preparing:
            dismissAskFailure()
            apply(.localNotice(.preparingAsk, recording: nil))
        case .recording(let id):
            apply(press.noteAsk(id, foreground: picker.foreground, now: effects.now()))
        case .ended:
            let run = press.endAsk(foreground: picker.foreground)
            if run != nil || picker.foreground?.state == .preparingAsk {
                apply(.update(nil, ifRun: run))
            }
        case .incompleteRecording:
            askFailure = .incompleteRecording
            let recording = press.askRecording
            _ = press.endAsk(foreground: picker.foreground)
            notSent(recording: recording, prompt: nil)
        case .failed(let failure):
            report(AskStartFailure(failure), recording: press.endAsk(foreground: picker.foreground))
        case .submissionFailed(let notice):
            report(notice, recording: nil)
        }
    }

    private func notSent(recording: RunID?, prompt: String?) {
        if let foreground = picker.foreground {
            let preparing = prompt == nil && foreground.state == .preparingAsk
            guard preparing || (recording != nil && foreground.run == recording) else { return }
        }
        let notice = AskStartFailure.incompleteRecording
        let previous = shown?.state
        apply(.localNotice(.refused(prompt: prompt, reason: notice.label), recording: recording))
        // The stream can finish before the call identifies its recording.
        if case .recordingWarning = previous { return }
        let message = prompt.map { "\($0) wasn’t sent because the recording was incomplete. Try again." }
        effects.announce(message ?? notice.message, .high)
    }

    private func report(_ notice: AskStartFailure, recording: RunID?) {
        askFailure = notice
        apply(.localNotice(.failed(notice.label), recording: recording))
        effects.announce(notice.message, .high)
    }

    func dismissAskFailure() {
        if askFailure != nil { askFailure = nil }
    }
}

extension StatusController {
    struct Effects {
        var now: @MainActor () -> Date
        var frontmostApp: @MainActor () -> NSRunningApplication?
        var isEnabled: @MainActor () -> Bool
        var schedule: @MainActor (_ delay: Duration, _ action: @escaping @MainActor () -> Void) -> AnyCancellable
        var promptName: @MainActor (RunID) -> String?
        var promptRunsChanged: AnyPublisher<Void, Never>
        var refusals: AnyPublisher<PromptHotkeys.Refusal, Never>
        var draw: @MainActor (Pill?, LiveLevel) -> Void
        var announce: @MainActor (String, NSAccessibilityPriorityLevel) -> Void
    }
}

extension StatusController.Effects {
    @MainActor static func live(prompts: PromptHotkeys) -> Self {
        let panel = FloatingPanel(width: OverlayStyle.pillWidth, bottomMargin: OverlayStyle.pillBottomMargin)
        return .init(
            now: { Date() },
            frontmostApp: { NSWorkspace.shared.frontmostApplication },
            isEnabled: { UserDefaults.standard.bool(forKey: StatusController.enabledKey) },
            schedule: { delay, action in
                let task = Task { @MainActor in
                    try? await Task.sleep(for: delay)
                    // A cancelled sleep wakes at once.
                    guard !Task.isCancelled else { return }
                    action()
                }
                return AnyCancellable { task.cancel() }
            },
            promptName: { [weak prompts] run in prompts?.runs.prompt(of: run) },
            // Published values arrive before they are stored, hence the hop.
            promptRunsChanged: prompts.$runs.receive(on: DispatchQueue.main).map { _ in }.eraseToAnyPublisher(),
            refusals: prompts.refusals.eraseToAnyPublisher(),
            draw: { pill, level in
                if let pill {
                    panel.show(StatusPillView(pill: pill, level: level))
                } else {
                    panel.hide()
                }
            },
            announce: { message, priority in
                NSAccessibility.post(
                    element: NSApp as Any,
                    notification: .announcementRequested,
                    userInfo: [.announcement: message, .priority: priority.rawValue])
            })
    }
}
