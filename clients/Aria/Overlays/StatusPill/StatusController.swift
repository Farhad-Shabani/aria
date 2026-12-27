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
    var elsewhere = Elsewhere()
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
                self?.apply(.outcome(.refused(prompt: refusal.prompt, failure: refusal.failure), run: nil))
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
        apply(press.apply(event, foreground: picker.foreground, now: effects.now(), frontmostApp: effects.frontmostApp))
    }

    /// From the event stream, which sends nil whenever it carries nothing.
    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) {
        let isUnclaimed = chat.map { chats.isUnclaimed($0.ticket) ?? elsewhere.awaitsTicket() } ?? false
        if let chat, !isUnclaimed, !elsewhere.shows(chat.ticket), let ended = ChatPill.ending(chat) { apply(ended) }
        chats.apply(chat, now: effects.now(), isUnclaimed: isUnclaimed)
        elsewhereChanged()
    }

    /// A chat can start here before its owner learns its ticket, and no other event may follow for
    /// as long as the assistant thinks.
    func elsewhereChanged() {
        chats.settle(shownElsewhere: elsewhere.shows, awaitsTicket: elsewhere.awaitsTicket())
        render()
    }

    /// A pill that ended keeps its place for its own lifetime, then lets go.
    /// A change that leaves the foreground alone leaves its expiry running.
    private func apply(_ change: PillChange?) {
        // The microphone, voice or Ask glow can change without replacing the foreground.
        guard let change else { return render() }
        show(picker.apply(change))
    }

    private func show(_ change: PillPicker.ForegroundChange) {
        guard case .changed(let next) = change else { return }
        expiry?.cancel()
        expiry = nil
        render()
        guard let next else { return }
        expiry = effects.schedule(next.life) { [weak self] in
            guard let self else { return }
            show(picker.expire(next))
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
            effects.announce(Pill.tooQuiet)
        }
        if let wanted, wanted.state.isUndoResult, wanted.state != shown?.state, let label = wanted.label {
            effects.announce(label)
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
            apply(.askNotice(.preparingAsk, recording: nil))
        case .recording(let id):
            apply(press.noteAsk(id, foreground: picker.foreground, now: effects.now()))
        case .ended:
            let run = press.endAsk(foreground: picker.foreground)
            if run != nil || picker.foreground?.state == .preparingAsk {
                apply(.clear(ifRun: run))
            }
        case .failed(let failure):
            report(AskStartFailure(failure), recording: press.endAsk(foreground: picker.foreground))
        case .submissionFailed(let notice):
            report(notice, recording: nil)
        }
    }

    private func report(_ notice: AskStartFailure, recording: RunID?) {
        askFailure = notice
        apply(.askNotice(.failed(notice.label), recording: recording))
        effects.announce(notice.message)
    }

    func dismissAskFailure() {
        if askFailure != nil { askFailure = nil }
    }
}

extension StatusController {
    /// The chats that have a place of their own on screen.
    @MainActor
    struct Elsewhere {
        var shows: (UInt64) -> Bool = { _ in false }
        /// Whether a run there has started and doesn't know its ticket yet.
        var awaitsTicket: () -> Bool = { false }
    }

    struct Effects {
        var now: @MainActor () -> Date
        var frontmostApp: @MainActor () -> NSRunningApplication?
        var isEnabled: @MainActor () -> Bool
        var schedule: @MainActor (_ delay: Duration, _ action: @escaping @MainActor () -> Void) -> AnyCancellable
        var promptName: @MainActor (RunID) -> String?
        var promptRunsChanged: AnyPublisher<Void, Never>
        var refusals: AnyPublisher<(prompt: String?, failure: DaemonFailure), Never>
        var draw: @MainActor (Pill?, LiveLevel) -> Void
        var announce: @MainActor (String) -> Void
    }
}

extension StatusController.Effects {
    @MainActor static func live(prompts: PromptHotkeys) -> Self {
        let panel = FloatingPanel(width: OverlayStyle.pillWidth, bottomMargin: OverlayStyle.pillBottomMargin)
        // Lives as long as the panel, so each show opens in the last look
        // while the new glass waits for its first reading.
        let glass = GlassLookModel()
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
                    panel.show(StatusPillView(pill: pill, level: level, glass: glass))
                } else {
                    panel.hide()
                }
            },
            announce: { message in
                NSAccessibility.post(
                    element: NSApp as Any,
                    notification: .announcementRequested,
                    userInfo: [.announcement: message, .priority: NSAccessibilityPriorityLevel.high.rawValue])
            })
    }
}
