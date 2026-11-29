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
    private var heard = HeardSpeaker()
    private var picker = PillPicker()
    /// The recording the daemon opened last. Only its opening event names it.
    private var lastRecording: UInt64?
    /// The app in front when that recording opened: where its words go.
    private var startApp = StartApp(bundleID: nil)
    /// That recording's route, which also only its opening event names.
    private var route = Aria_Daemon_V1_TranscriptRoute.unspecified
    /// Where that recording captures, as its CAPTURING event says.
    private var capturedOn: CapturedOn?
    private var asks = AsksInFlight()
    /// The last recording a chat press started. Its events carry no sign of
    /// the chat, so the press reports it.
    private var askRecording: RunID?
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
        guard let event else {
            self.heard.apply(nil)
            self.lastRecording = nil
            self.capturedOn = nil
            // A new daemon numbers its recordings from 1 again.
            self.askRecording = nil
            self.apply(.reset)
            return
        }
        if event.stage == .recording {
            self.lastRecording = event.recordingID
            self.route = event.route
            self.startApp = StartApp(bundleID: effects.frontmostApp()?.bundleIdentifier)
            self.capturedOn = nil
        }
        if event.stage == .capturing, event.recordingID == self.lastRecording {
            self.capturedOn = CapturedOn(event)
        }
        self.hear(event)
        if let foreground = picker.foreground,
            let state = foreground.state.segment(event.stage, startApp: self.startApp)
        {
            self.apply(.show(state, run: foreground.run))
            return
        }
        // It follows the terminal stage, whose pill it keeps.
        if event.stage == .returnDropped {
            self.apply(
                .show(.returnDropped(after: picker.foreground?.state), run: self.lastRecording.map(RunID.recording)))
            return
        }
        guard let state = PillState(event, now: effects.now(), frontApp: effects.frontmostApp()?.localizedName)
        else { return }
        let run = self.lastRecording.map(RunID.recording)
        guard let shown = state.pill(for: self.route) else {
            // Text handed back ends only its own recording's pill, never a
            // refusal that beat its last event here.
            self.apply(.clear(ifRun: run))
            return
        }
        self.apply(.show(shown, run: run))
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

    private func hear(_ event: Aria_Daemon_V1_DictationEvent) {
        heard.apply(event)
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
            case .recording, nil: foreground == nil ? nil : heard.voice.map(VoiceEmphasis.init)
            }
        let prompt = run.flatMap(effects.promptName)
        let glows = Pill.glows(run: run, chat: askRecording, prompt: prompt)
        let wanted =
            enabled
            ? live.map { Pill(state: $0, prompt: prompt, voice: voice, glows: glows, capturedOn: capturedOn) } : nil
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
        // A ticket is Aria's work anyway; only the recording needs marking.
        guard case .recording = run else { return }
        askRecording = run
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
