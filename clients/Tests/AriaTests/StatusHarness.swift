import AppKit
import Combine

@testable import Aria

/// A clock the test moves by hand. An expiry the controller schedules is
/// recorded at once, with its wake time, and runs when the test advances past
/// it, unless it was cancelled first.
@MainActor
final class FakeClock {
    private final class Scheduled {
        let wake: Date
        let action: @MainActor () -> Void
        var isCancelled = false

        init(wake: Date, action: @escaping @MainActor () -> Void) {
            self.wake = wake
            self.action = action
        }
    }

    private(set) var now = Date(timeIntervalSince1970: 1_000)
    private var scheduled: [Scheduled] = []

    func schedule(_ delay: Duration, _ action: @escaping @MainActor () -> Void) -> AnyCancellable {
        let parts = delay.components
        let seconds = TimeInterval(parts.seconds) + TimeInterval(parts.attoseconds) / 1e18
        let entry = Scheduled(wake: now.addingTimeInterval(seconds), action: action)
        scheduled.append(entry)
        return AnyCancellable { entry.isCancelled = true }
    }

    /// Moves the clock on and runs every action now due, earliest first,
    /// including any a due action schedules.
    func advance(by seconds: TimeInterval) {
        now = now.addingTimeInterval(seconds)
        scheduled.removeAll(where: \.isCancelled)
        while let next = scheduled.filter({ !$0.isCancelled && $0.wake <= now }).min(by: { $0.wake < $1.wake }) {
            scheduled.removeAll { $0 === next }
            next.action()
        }
    }
}

/// Owns a `StatusController` with every effect faked: the clock, the app in
/// front, the setting, prompt names, and the panel, which records each
/// `Pill?` it is asked to draw.
@MainActor
final class StatusHarness {
    /// What the faked effects read, and the panel's record of each draw.
    private final class Fakes {
        var isEnabled = true
        var promptNames: [RunID: String] = [:]
        var draws: [Pill?] = []
    }

    let clock = FakeClock()
    let prompts = PromptHotkeys(events: DaemonEvents())
    let controller: StatusController
    private let fakes = Fakes()

    var isEnabled: Bool {
        get { fakes.isEnabled }
        set { fakes.isEnabled = newValue }
    }

    var promptNames: [RunID: String] {
        get { fakes.promptNames }
        set { fakes.promptNames = newValue }
    }

    var draws: [Pill?] { fakes.draws }

    init() {
        let effects = StatusController.Effects(
            now: { [clock] in clock.now },
            frontmostApp: { nil },
            isEnabled: { [fakes] in fakes.isEnabled },
            schedule: { [clock] delay, action in clock.schedule(delay, action) },
            promptName: { [fakes] run in fakes.promptNames[run] },
            draw: { [fakes] pill, _ in fakes.draws.append(pill) })
        controller = StatusController(events: DaemonEvents(), prompts: prompts, effects: effects)
        controller.start()
    }

    /// The pill on screen: the last one drawn, or none.
    var shown: Pill? { draws.last ?? nil }

    func receive(_ event: Aria_Daemon_V1_DictationEvent?) {
        controller.receive(event)
    }

    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) {
        controller.receive(chat)
    }

    func refuse(prompt: String?) {
        prompts.refusals.send((prompt, .refused(.promptUnreadable)))
    }

    /// Flips the setting and posts the notice the controller listens for.
    func setEnabled(_ enabled: Bool) async {
        isEnabled = enabled
        NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: nil)
        // The controller hears the notice on the main operation queue. An
        // operation queued after it runs once the controller has.
        await withCheckedContinuation { continuation in
            OperationQueue.main.addOperation { continuation.resume() }
        }
    }
}

/// Builds daemon events with only the fields a test names.
enum StatusEvents {
    static func dictation(
        _ stage: Aria_Daemon_V1_DictationStage,
        recording: UInt64 = 1,
        _ configure: (inout Aria_Daemon_V1_DictationEvent) -> Void = { _ in }
    ) -> Aria_Daemon_V1_DictationEvent {
        var event = Aria_Daemon_V1_DictationEvent()
        event.stage = stage
        event.recordingID = recording
        configure(&event)
        return event
    }

    static func chat(
        _ stage: Aria_Daemon_V1_ChatStage,
        ticket: UInt64,
        step: Aria_Daemon_V1_ChatStep = .thinking
    ) -> Aria_Daemon_V1_ChatEvent {
        var event = Aria_Daemon_V1_ChatEvent()
        event.stage = stage
        event.ticket = ticket
        event.step = step
        return event
    }
}
