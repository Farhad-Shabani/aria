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

    private let events: DaemonEvents
    private let prompts: PromptHotkeys
    private let effects: Effects
    /// Tickets something else shows.
    var skips: @MainActor (UInt64) -> Bool = { _ in false }
    private var picker = PillPicker()
    private var press = PressPill()
    private var asks = AsksInFlight()
    private var runsChange: AnyCancellable?
    private var refusalsChange: AnyCancellable?
    private var shown: Pill?
    /// The microphone, as of the last level the daemon sent. The ribbon
    /// reads it every frame, so a new level needs no redraw of the pill.
    private let level = LiveLevel()
    /// Clears a finished press once its words have been read.
    private var expiry: Task<Void, Never>?

    /// Shares the caption's stream: one subscription feeds every overlay.
    init(events: DaemonEvents, prompts: PromptHotkeys, effects: Effects) {
        self.events = events
        self.prompts = prompts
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
        // Published values arrive before they are stored, hence the hop.
        runsChange = prompts.$runs.receive(on: DispatchQueue.main).sink { [weak self] _ in
            MainActor.assumeIsolated { self?.promptRunsChanged() }
        }
        refusalsChange = prompts.refusals.sink { [weak self] refusal in
            MainActor.assumeIsolated {
                self?.apply(.show(.refused(prompt: refusal.prompt, failure: refusal.failure), run: nil))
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
        let change = press.apply(
            event, foreground: picker.foreground, now: effects.now(), frontmostApp: effects.frontmostApp)
        // An event can change the press's microphone or voice with nothing
        // new in front.
        if event != nil { render() }
        if let change { apply(change) }
    }

    /// From the event stream, which sends nil whenever it carries nothing.
    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) {
        // Events can come before the owner learns its ticket, so the chat may already be in
        // flight here. It ends now, since its reply is skipped.
        if let chat, skips(chat.ticket) {
            self.asks.forget(chat.ticket)
            self.render()
            return
        }
        if let chat, let ended = PillState(ended: chat) {
            self.apply(.show(ended, run: .ticket(chat.ticket)))
        }
        self.asks.apply(chat, now: effects.now())
        self.render()
    }

    /// A chord learns its recording and ticket on its own call, which can
    /// land after the event that opened them, so a late name redraws.
    func promptRunsChanged() {
        render()
    }

    /// A pill that ended keeps its place for its own lifetime, then lets go.
    /// A change that leaves the foreground alone leaves its expiry running.
    private func apply(_ change: PillChange) {
        guard case .changed(let next) = picker.apply(change) else { return }
        expiry?.cancel()
        expiry = nil
        render()
        guard let next else { return }
        expiry = Task { [weak self, sleep = effects.sleep] in
            try? await sleep(next.life)
            guard !Task.isCancelled else { return }
            self?.picker.expire(next)
            self?.render()
        }
    }

    private func render() {
        // A press is the person's turn; it outranks whatever an agent is doing.
        let foreground = picker.foreground
        let live = foreground?.state ?? PillState(asks: asks)
        if self.live != live { self.live = live }
        let run = foreground == nil ? asks.oldest.map { RunID.ticket($0.ticket) } : foreground?.run
        let enabled = effects.isEnabled()
        // Only a press is spoken; an agent's step has no voice to show.
        let voice: VoiceEmphasis? =
            switch foreground?.run {
            case .ticket: nil
            case .recording, nil: foreground == nil ? nil : press.voice.map(VoiceEmphasis.init)
            }
        let prompt = run.flatMap(effects.promptName)
        let glows = Pill.glows(run: run, chat: press.askRecording, prompt: prompt)
        let wanted =
            enabled
            ? live.map { Pill(state: $0, prompt: prompt, voice: voice, glows: glows, capturedOn: press.capturedOn) }
            : nil
        guard wanted != shown else { return }
        shown = wanted
        // A new press starts from silence rather than the last one's level.
        if case .recording = wanted?.state { level.value = 0 }
        effects.draw(wanted, level)
    }

    func noteDelivery(_ outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) {
        switch outcome {
        case .success(.copied): apply(.show(.replied(copied: true), run: nil))
        case .success: break
        case .failure: apply(.show(.failed("couldn’t type"), run: nil))
        }
    }

    func noteAsk(_ run: RunID) {
        guard press.noteAsk(run) else { return }
        render()
    }
}

extension StatusController {
    /// What the pill reads from, and draws to, outside its own state.
    struct Effects {
        var now: @MainActor () -> Date
        var frontmostApp: @MainActor () -> NSRunningApplication?
        var isEnabled: @MainActor () -> Bool
        var sleep: @Sendable (Duration) async throws -> Void
        var promptName: @MainActor (RunID) -> String?
        var draw: @MainActor (Pill?, LiveLevel) -> Void
    }
}

extension StatusController.Effects {
    @MainActor static func live(prompts: PromptHotkeys) -> Self {
        let panel = FloatingPanel(width: OverlayStyle.pillWidth, bottomMargin: OverlayStyle.pillBottomMargin)
        return .init(
            now: { Date() },
            frontmostApp: { NSWorkspace.shared.frontmostApplication },
            isEnabled: { UserDefaults.standard.bool(forKey: StatusController.enabledKey) },
            sleep: { try await Task.sleep(for: $0) },
            promptName: { [weak prompts] run in prompts?.runs.prompt(of: run) },
            draw: { pill, level in
                if let pill {
                    panel.show(StatusPillView(pill: pill, level: level))
                } else {
                    panel.hide()
                }
            })
    }
}
