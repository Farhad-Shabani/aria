import AppKit
import Synchronization

@testable import Aria

/// A clock the test moves by hand. An expiry sleeps on it until the test
/// advances past its wake time, and a cancelled sleep wakes at once, as
/// `Task.sleep` does.
@MainActor
final class FakeClock {
    private(set) var now = Date(timeIntervalSince1970: 1_000)
    private var sleepers: [(wake: Date, sleeper: Sleeper)] = []

    /// When each sleep still waiting will wake, earliest first.
    var pendingWakes: [Date] { sleepers.filter { $0.sleeper.isPending }.map(\.wake).sorted() }

    func sleep(for duration: Duration) async throws {
        let wake = now.addingTimeInterval(Self.seconds(duration))
        let sleeper = Sleeper()
        sleepers.append((wake, sleeper))
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { sleeper.wait($0) }
        } onCancel: {
            sleeper.cancel()
        }
    }

    /// Moves the clock on, wakes every sleep now due, and lets the woken
    /// work run.
    func advance(by seconds: TimeInterval) async {
        now = now.addingTimeInterval(seconds)
        let due = sleepers.filter { $0.wake <= now }
        sleepers.removeAll { $0.wake <= now }
        for entry in due { entry.sleeper.wake() }
        await settle()
    }

    /// Ends every sleep still waiting, so no expiry outlives its test.
    func cancelSleeps() async {
        let waiting = sleepers
        sleepers = []
        for entry in waiting { entry.sleeper.cancel() }
        await settle()
    }

    /// Lets work queued on the main actor run, such as a cancelled expiry.
    func settle() async {
        for _ in 0..<20 { await Task.yield() }
    }

    private static func seconds(_ duration: Duration) -> TimeInterval {
        let parts = duration.components
        return TimeInterval(parts.seconds) + TimeInterval(parts.attoseconds) / 1e18
    }
}

/// One sleep's continuation, resumed exactly once: by a wake or a cancel,
/// whichever comes first.
private final class Sleeper: Sendable {
    private struct State {
        var continuation: CheckedContinuation<Void, any Error>?
        var isCancelled = false
        var isDone = false
    }

    private let state = Mutex(State())

    var isPending: Bool { state.withLock { !$0.isDone && !$0.isCancelled } }

    func wait(_ continuation: CheckedContinuation<Void, any Error>) {
        let cancelled = state.withLock { state in
            guard !state.isCancelled else {
                state.isDone = true
                return true
            }
            state.continuation = continuation
            return false
        }
        if cancelled { continuation.resume(throwing: CancellationError()) }
    }

    func wake() {
        take()?.resume()
    }

    func cancel() {
        let continuation = state.withLock { state in
            state.isCancelled = true
            return take(&state)
        }
        continuation?.resume(throwing: CancellationError())
    }

    private func take() -> CheckedContinuation<Void, any Error>? {
        state.withLock { take(&$0) }
    }

    private func take(_ state: inout State) -> CheckedContinuation<Void, any Error>? {
        guard !state.isDone, let continuation = state.continuation else { return nil }
        state.isDone = true
        state.continuation = nil
        return continuation
    }
}

/// What the harness drives: the production controller, or the oracle that
/// pins its behavior.
@MainActor
protocol StatusSubject: AnyObject {
    init(events: DaemonEvents, prompts: PromptHotkeys, effects: StatusController.Effects)
    var live: PillState? { get }
    var skips: @MainActor (UInt64) -> Bool { get set }
    func start()
    func receive(_ event: Aria_Daemon_V1_DictationEvent?)
    func receive(_ chat: Aria_Daemon_V1_ChatEvent?)
    func promptRunsChanged()
    func noteDelivery(_ outcome: Result<Aria_Daemon_V1_DeliveryOutcome, any Error>)
    func noteAsk(_ run: RunID)
}

extension StatusController: StatusSubject {}
extension StatusOracle: StatusSubject {}

/// Owns a status subject with every effect faked: the clock, the app in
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
    let controller: any StatusSubject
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

    init(_ subject: any StatusSubject.Type = StatusController.self) {
        let effects = StatusController.Effects(
            now: { [clock] in clock.now },
            frontmostApp: { nil },
            isEnabled: { [fakes] in fakes.isEnabled },
            sleep: { [clock] duration in try await clock.sleep(for: duration) },
            promptName: { [fakes] run in fakes.promptNames[run] },
            draw: { [fakes] pill, _ in fakes.draws.append(pill) })
        controller = subject.init(events: DaemonEvents(), prompts: prompts, effects: effects)
        controller.start()
    }

    /// The pill on screen: the last one drawn, or none.
    var shown: Pill? { draws.last ?? nil }

    func receive(_ event: Aria_Daemon_V1_DictationEvent?) async {
        controller.receive(event)
        await clock.settle()
    }

    func receive(_ chat: Aria_Daemon_V1_ChatEvent?) async {
        controller.receive(chat)
        await clock.settle()
    }

    func refuse(prompt: String?) async {
        refuseNow(prompt: prompt)
        await clock.settle()
    }

    func refuseNow(prompt: String?) {
        prompts.refusals.send((prompt, .refused(.promptUnreadable)))
    }

    /// Flips the setting and posts the notice the controller listens for.
    func setEnabled(_ enabled: Bool) async {
        isEnabled = enabled
        NotificationCenter.default.post(name: UserDefaults.didChangeNotification, object: nil)
        await clock.settle()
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
