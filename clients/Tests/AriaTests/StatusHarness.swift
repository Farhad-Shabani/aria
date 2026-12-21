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

    func advance(by seconds: TimeInterval) {
        now = now.addingTimeInterval(seconds)
        scheduled.removeAll(where: \.isCancelled)
        while let next = scheduled.filter({ !$0.isCancelled && $0.wake <= now }).min(by: { $0.wake < $1.wake }) {
            scheduled.removeAll { $0 === next }
            next.action()
        }
    }
}

@MainActor
final class StatusHarness {
    private final class Fakes {
        var isEnabled = true
        var frontmostApp: NSRunningApplication?
        var promptNames: [RunID: String] = [:]
        var draws: [Pill?] = []
        var announcements: [(message: String, priority: NSAccessibilityPriorityLevel)] = []
    }

    let clock = FakeClock()
    let promptRunsChanged = PassthroughSubject<Void, Never>()
    let refusals = PassthroughSubject<PromptHotkeys.Refusal, Never>()
    let controller: StatusController
    private let fakes = Fakes()

    var isEnabled: Bool {
        get { fakes.isEnabled }
        set { fakes.isEnabled = newValue }
    }

    var frontmostApp: NSRunningApplication? {
        get { fakes.frontmostApp }
        set { fakes.frontmostApp = newValue }
    }

    var promptNames: [RunID: String] {
        get { fakes.promptNames }
        set { fakes.promptNames = newValue }
    }

    var draws: [Pill?] { fakes.draws }
    var announcements: [String] { fakes.announcements.map(\.message) }
    var priorities: [NSAccessibilityPriorityLevel] { fakes.announcements.map(\.priority) }

    init() {
        let effects = StatusController.Effects(
            now: { [clock] in clock.now },
            frontmostApp: { [fakes] in fakes.frontmostApp },
            isEnabled: { [fakes] in fakes.isEnabled },
            schedule: { [clock] delay, action in clock.schedule(delay, action) },
            promptName: { [fakes] run in fakes.promptNames[run] },
            promptRunsChanged: promptRunsChanged.eraseToAnyPublisher(),
            refusals: refusals.eraseToAnyPublisher(),
            draw: { [fakes] pill, _ in fakes.draws.append(pill) },
            announce: { [fakes] message, priority in fakes.announcements.append((message, priority)) })
        controller = StatusController(events: DaemonEvents(), effects: effects)
        controller.start()
    }

    var shown: Pill? { draws.last ?? nil }

    func receive(_ event: Aria_Daemon_V1_DictationEvent?) {
        controller.receive(event)
    }

    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) {
        controller.receive(chat)
    }

    func refuse(prompt: String?) {
        refusals.send(.init(prompt: prompt, recording: nil, failure: .daemon(.refused(.promptUnreadable))))
    }
}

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

    static func delivered(
        recording: UInt64 = 1,
        outcome: Aria_Daemon_V1_DeliveryOutcome,
        words: UInt32
    ) -> Aria_Daemon_V1_DictationEvent {
        dictation(.delivered, recording: recording) {
            $0.outcome = outcome
            $0.wordCount = words
        }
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
