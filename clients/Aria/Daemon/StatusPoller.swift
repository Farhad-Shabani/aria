import Foundation
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "StatusPoller")

enum StartBlocker: Equatable {
    case backgroundItemOff
    case settingsInvalid(InvalidSettings)
    case serverUnpaired
    case sttModelMissing
}

/// Why the last start or stop went wrong, in words a user can act on. The
/// underlying error goes to the log.
enum DaemonControlFailure: Equatable {
    case start
    case stop
    case restart
    case stillRunning
    case unresponsive
    case stopped
    case blocked(StartBlocker)

    static func starting(_ error: any Error, otherwise failure: Self) -> Self {
        if case DaemonProcessError.agentDisabled = error { return .blocked(.backgroundItemOff) }
        return failure
    }

    /// Nil when Finish Setting Up Aria explains the failure as a step.
    var message: String? {
        switch self {
        case .start: "Aria couldn’t start. Run `aria doctor` in Terminal to see why."
        case .stop: "Aria couldn’t stop. Run `aria doctor` in Terminal to see why."
        case .restart: "Aria couldn’t restart. Run `aria doctor` in Terminal to see why."
        case .stillRunning: "Aria didn’t stop in time. Try again."
        case .unresponsive: "Aria started but didn’t respond. Run `aria doctor` in Terminal to see why."
        case .stopped: "Aria stopped. Turn it on again."
        case .blocked: nil
        }
    }
}

/// Publishes daemon state for the menu bar. Polls every few seconds;
/// `working` bridges the gap while a start/stop command is in flight so
/// the UI can disable the toggle.
@MainActor
final class StatusPoller: ObservableObject {
    @Published private(set) var state: DaemonState = .stopped
    @Published private(set) var failure: DaemonControlFailure?

    private enum Command { case start, stop }

    private let client: any DaemonControlling
    /// How often a start or stop is checked for, up to 20 times.
    private let probeInterval: Duration
    private var timer: Timer?
    /// The last start or stop asked for here, until it lands. Whatever ends or starts the daemon
    /// later has another cause, such as `aria service stop`.
    private var lastCommand: Command?
    /// Goes up with every start or stop, so an answer that one overtook is dropped.
    private var commandsSent = 0
    /// A restart from outside leaves Aria gone for up to 5 seconds and looks like a stop meanwhile.
    private static let pollsBeforeExplaining = 3
    private var pollsGone = 0

    init(client: any DaemonControlling, probeInterval: Duration = .milliseconds(500)) {
        self.client = client
        self.probeInterval = probeInterval
    }

    func startPolling(interval: TimeInterval = 3.0) {
        guard timer == nil else { return }
        Task { await ensureRunning() }
        let timer = Timer(timeInterval: interval, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in await self?.pollOnce() }
        }
        // .common, not .default — menu tracking switches the run loop to
        // .eventTracking, which suspends default-mode timers while the
        // menu is held open.
        RunLoop.main.add(timer, forMode: .common)
        self.timer = timer
    }

    func pollOnce() async {
        guard state != .working else { return }
        let sent = commandsSent
        let liveness = await client.liveness()
        guard sent == commandsSent else { return }
        switch liveness {
        case .ready:
            // A slow start can answer after its failure was shown.
            if state == .stopped || failure == .unresponsive { failure = nil }
            state = .running
            startLanded()
            pollsGone = 0
        case .starting: break
        case .notRunning:
            let wasTurnedOff = lastCommand == .stop
            if wasTurnedOff { lastCommand = nil }
            if state == .running {
                state = .stopped
                pollsGone = wasTurnedOff ? 0 : 1
            } else if pollsGone > 0 {
                pollsGone += 1
                guard pollsGone == Self.pollsBeforeExplaining else { return }
                pollsGone = 0
                await explainStop()
            } else {
                await startOnceUnblocked()
            }
        }
    }

    /// The app open means the daemon runs: a stopped daemon is started once,
    /// as if the user had pressed the toggle.
    func ensureRunning() async {
        do {
            try await client.retireLegacyService()
        } catch {
            log.error("Retiring the legacy service failed: \(error.localizedDescription, privacy: .private)")
            failure = .start
            return
        }
        await pollOnce()
        if state == .stopped {
            await toggle()
        }
    }

    func toggle() async {
        guard state != .working else { return }
        let shouldStart = state != .running
        send(shouldStart ? .start : .stop)
        let blocker = shouldStart ? (try? await self.blocker()) : nil
        do {
            if shouldStart {
                try await client.start()
                state = await awaitRunning()
                await explainStop(blockedBy: blocker)
            } else {
                try await client.stop()
                state = .stopped
            }
        } catch {
            log.error(
                "Daemon \(shouldStart ? "start" : "stop", privacy: .public) failed: \(error.localizedDescription, privacy: .private)"
            )
            failure = shouldStart ? .starting(error, otherwise: .start) : .stop
            state = await stateAfterFailure()
            if shouldStart {
                await explainStop(blockedBy: blocker)
            } else if state == .running {
                lastCommand = nil
            }
        }
    }

    /// Whether Aria was just turned off here, until the daemon is gone.
    var isTurnedOff: Bool { lastCommand == .stop }

    private func send(_ command: Command) {
        lastCommand = command
        commandsSent += 1
        state = .working
        failure = nil
        pollsGone = 0
    }

    private func startLanded() {
        if lastCommand == .start { lastCommand = nil }
    }

    /// A daemon that holds its socket without answering still runs, so the
    /// switch can stop it.
    private func stateAfterFailure() async -> DaemonState {
        await client.liveness() == .notRunning ? .stopped : .running
    }

    /// Checks what blocks a start before it tries one, since a start clears
    /// the failure, and with it the step that explains it. A check that can't
    /// run says nothing, so the step stays.
    private func startOnceUnblocked() async {
        guard case .blocked = failure else { return }
        let sent = commandsSent
        let blocker: StartBlocker?
        do {
            blocker = try await self.blocker()
        } catch {
            log.error("Checking what blocks a start failed: \(String(describing: error), privacy: .private)")
            return
        }
        guard sent == commandsSent, state == .stopped else { return }
        if let blocker {
            if failure != .blocked(blocker) { failure = .blocked(blocker) }
        } else if lastCommand == .start {
            await toggle()
        } else {
            failure = .stopped
        }
    }

    /// `known` blocked the start as it began. A person can fix it before the start gives up, and the
    /// next poll then starts Aria.
    private func explainStop(blockedBy known: StartBlocker? = nil) async {
        guard state == .stopped else { return }
        let sent = commandsSent
        var blocker: StartBlocker?
        do {
            blocker = try await self.blocker()
        } catch {
            log.error("Explaining a stop failed: \(String(describing: error), privacy: .private)")
        }
        guard sent == commandsSent, state == .stopped else { return }
        if let blocker = blocker ?? known {
            failure = .blocked(blocker)
        } else if failure == nil {
            failure = .stopped
        }
    }

    /// In the order they stop a start.
    private func blocker() async throws -> StartBlocker? {
        if await client.isBackgroundItemOff() { return .backgroundItemOff }
        if let invalid = try await client.invalidSettings() { return .settingsInvalid(invalid) }
        let inspection = try await client.inspection()
        if SetupStatus.isServerUnpaired(in: inspection) { return .serverUnpaired }
        return SetupStatus.isMissingSttModel(in: inspection) ? .sttModelMissing : nil
    }

    enum RestartFailure: LocalizedError {
        case busy
        case stillRunning

        var errorDescription: String? {
            switch self {
            case .busy: return "Aria is busy starting or stopping. Try again in a moment."
            case .stillRunning: return DaemonControlFailure.stillRunning.message
            }
        }
    }

    /// A daemon that won't exit is left running.
    func restart() async throws {
        guard state != .working else { throw RestartFailure.busy }
        send(.start)
        if await !client.hasExited() {
            do {
                try await client.stop()
            } catch {
                log.error("Daemon stop before restart failed: \(error.localizedDescription, privacy: .private)")
                failure = .restart
            }
        }
        guard await awaitExit() else {
            failure = .stillRunning
            state = await stateAfterFailure()
            throw RestartFailure.stillRunning
        }
        let blocker = try? await self.blocker()
        do {
            try await client.start()
            failure = nil
            state = await awaitRunning()
        } catch {
            log.error("Daemon start after restart failed: \(error.localizedDescription, privacy: .private)")
            failure = .starting(error, otherwise: .restart)
            state = await stateAfterFailure()
        }
        await explainStop(blockedBy: blocker)
    }

    private func awaitExit() async -> Bool {
        for _ in 0..<20 {
            if await client.hasExited() { return true }
            try? await Task.sleep(for: probeInterval)
        }
        return false
    }

    /// A launch returns before the daemon serves, so `working` holds until it
    /// answers or the probes run out.
    private func awaitRunning() async -> DaemonState {
        for _ in 0..<20 {
            if await client.liveness() == .ready {
                startLanded()
                return .running
            }
            try? await Task.sleep(for: probeInterval)
        }
        log.error("Daemon launched but never answered")
        failure = .unresponsive
        return await stateAfterFailure()
    }
}

extension StatusPoller {
    /// The poller shows a failure.
    func restartToApply() async {
        do {
            try await restart()
        } catch {
            log.error("Restart to apply failed: \(String(describing: error), privacy: .private)")
        }
    }
}
