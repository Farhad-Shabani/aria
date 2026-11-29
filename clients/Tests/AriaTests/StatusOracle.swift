// A frozen copy of `StatusController` at the commit that pinned its event
// sequences. The split must match it on every input. Never edit it to match
// new code: a mismatch is a regression in the new code.

import AppKit
import Combine

@testable import Aria

/// Shows the status pill while a press or a chat is in flight, and tells
/// the menu bar what it would show.
@MainActor
final class StatusOracle: ObservableObject {
    static let enabledKey = "statusPillEnabled"
    static let isEnabledByDefault = true

    /// What the pill would show, for the menu bar, even with the pill turned off.
    @Published private(set) var live: PillState?

    private let events: DaemonEvents
    private let prompts: PromptHotkeys
    private let effects: StatusController.Effects
    /// Tickets something else shows.
    var skips: @MainActor (UInt64) -> Bool = { _ in false }
    private var heard = HeardSpeaker()
    private var foregroundState: PillState?
    private var foregroundRun: RunID?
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
    init(events: DaemonEvents, prompts: PromptHotkeys, effects: StatusController.Effects) {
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
            MainActor.assumeIsolated { self?.show(.refused(prompt: refusal.prompt, failure: refusal.failure)) }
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
            self.show(nil)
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
        if let state = self.foregroundState?.segment(event.stage, startApp: self.startApp) {
            self.show(state, run: self.foregroundRun)
            return
        }
        // It follows the terminal stage, whose pill it keeps.
        if event.stage == .returnDropped {
            self.show(.returnDropped(after: self.foregroundState), run: self.lastRecording.map(RunID.recording))
            return
        }
        guard let state = PillState(event, now: effects.now(), frontApp: effects.frontmostApp()?.localizedName)
        else { return }
        let run = self.lastRecording.map(RunID.recording)
        guard let shown = state.pill(for: self.route) else {
            // Text handed back ends only its own recording's pill, never a
            // refusal that beat its last event here.
            if self.foregroundRun == run { self.show(nil) }
            return
        }
        self.show(shown, run: run)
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
            self.show(ended, run: .ticket(chat.ticket))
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

    /// A press that ended keeps the pill for its own lifetime, then lets go.
    private func show(_ state: PillState?, run: RunID? = nil) {
        expiry?.cancel()
        expiry = nil
        foregroundState = state
        foregroundRun = run
        render()
        guard let life = state?.life else { return }
        expiry = Task { [weak self, sleep = effects.sleep] in
            try? await sleep(life)
            guard !Task.isCancelled else { return }
            self?.foregroundState = nil
            self?.render()
        }
    }

    private func render() {
        // A press is the person's turn; it outranks whatever an agent is doing.
        let live = foregroundState ?? PillState(asks: asks)
        if self.live != live { self.live = live }
        let run = foregroundState == nil ? asks.oldest.map { RunID.ticket($0.ticket) } : foregroundRun
        let enabled = effects.isEnabled()
        // Only a press is spoken; an agent's step has no voice to show.
        let voice: VoiceEmphasis? =
            switch foregroundRun {
            case .ticket: nil
            case .recording, nil: foregroundState == nil ? nil : heard.voice.map(VoiceEmphasis.init)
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
        case .success(.copied): show(.replied(copied: true))
        case .success: break
        case .failure: show(.failed("couldn’t type"))
        }
    }

    func noteAsk(_ run: RunID) {
        // A ticket is Aria's work anyway; only the recording needs marking.
        guard case .recording = run else { return }
        askRecording = run
        render()
    }
}

// Frozen with the oracle: the chat tracking it read at that commit.
struct AsksInFlight: Equatable {
    private var asks: [UInt64: PendingAsk] = [:]

    var count: Int { asks.count }
    var oldest: PendingAsk? { asks.min(by: { $0.key < $1.key })?.value }

    /// Drops an ask that something else shows from here on.
    mutating func forget(_ ticket: UInt64) {
        asks[ticket] = nil
    }

    /// `nil` is the stream going away, and every ask with it.
    mutating func apply(_ event: Aria_Daemon_V1_ChatEvent?, now: Date = Date()) {
        guard let event else {
            asks = [:]
            return
        }
        switch event.stage {
        case .working:
            var ask =
                asks[event.ticket]
                ?? PendingAsk(ticket: event.ticket, step: .thinking, skill: "", since: now)
            ask.step = event.step
            ask.skill = event.skill
            asks[event.ticket] = ask
        case .replied, .failed: asks[event.ticket] = nil
        default: break
        }
    }
}

extension PillState {
    init?(asks: AsksInFlight) {
        guard let oldest = asks.oldest else { return nil }
        var step = oldest.stepLabel
        if asks.count > 1 {
            step += " · +\(asks.count - 1)"
        }
        self = .asking(step, since: oldest.since)
    }
}
