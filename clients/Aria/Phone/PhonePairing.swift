import AppKit
import Combine
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "PhonePairing")

@MainActor
final class PhonePairing: ObservableObject {
    nonisolated private static let pollInterval: Duration = .seconds(2)

    /// Mirrors CODE_LIFETIME in crates/aria-daemon/src/daemon/relay/code.rs.
    static let codeLifetime: TimeInterval = 60

    /// Near expiry the wait shrinks toward zero, so polls never come closer
    /// together than this.
    nonisolated private static let minimumPoll: Duration = .milliseconds(250)

    enum Status: Equatable {
        case loading
        case relayOff
        case daemonOff
        case failed
        case live(PairingInvite, expiresAt: Date)
        case restarting
    }

    nonisolated static let codeWaiting = "The pairing code shows once Aria is running."
    nonisolated static let codeFailure = "Aria couldn’t make a pairing code. Run `aria doctor` in Terminal to see why."

    @Published private(set) var status: Status = .loading
    @Published private(set) var phonePairedAt: Date?
    enum PhoneList: Equatable {
        case loading
        case listed([PairedPhone])
        case failed
    }

    static let listFailure = "Aria couldn’t list your phones. It keeps trying."

    /// The phones your Mac pins, as the daemon last listed them.
    @Published private(set) var phones: PhoneList = .loading
    /// The switch position shown while pairing turns on or off. Nil otherwise.
    @Published private(set) var targetIsOn: Bool?
    @Published private(set) var actionError: String?

    private let poller: StatusPoller
    private let daemon: PairingDaemon
    /// Goes up each time this object restarts the daemon or revokes a device. A
    /// poll that started before sees a different number and drops its answer.
    private var generation = 0
    /// The daemon's pairing count at the last poll. Nil until one answers.
    private var pairingCount: UInt64?
    /// The views showing pairing now. They share one poll loop.
    private var viewers = 0
    private var polling: Task<Void, Never>?
    private var pollerChange: AnyCancellable?

    init(poller: StatusPoller, daemon: PairingDaemon = .live) {
        self.poller = poller
        self.daemon = daemon
        // `canSwitch` and `canRevoke` read the poller's state.
        pollerChange = poller.$state.sink { [weak self] _ in self?.objectWillChange.send() }
    }

    private var isLive: Bool {
        if case .live = status { return true }
        return false
    }

    var isOn: Bool {
        targetIsOn ?? isLive
    }

    var canSwitch: Bool {
        targetIsOn == nil && poller.state != .working && (isLive || status == .relayOff)
    }

    var canRevoke: Bool {
        targetIsOn == nil && poller.state != .working
    }

    /// Polls until the calling task is cancelled. Views showing pairing at
    /// once share one loop, and the first starts afresh: nothing seen while
    /// no view showed it counts as just now.
    func run() async {
        viewers += 1
        if viewers == 1 { startPolling() }
        while !Task.isCancelled {
            try? await Task.sleep(for: .seconds(3600))
        }
        viewers -= 1
        if viewers == 0 {
            polling?.cancel()
            polling = nil
        }
    }

    private func startPolling() {
        pairingCount = nil
        phonePairedAt = nil
        phones = .loading
        actionError = nil
        // A restart in progress still owns the status.
        if status != .restarting { status = .loading }
        polling = Task { [weak self] in
            while !Task.isCancelled, let self {
                // A restart in progress would read as the daemon being off.
                let next = status == .restarting ? Self.pollInterval : await poll()
                try? await Task.sleep(for: next)
            }
        }
    }

    @discardableResult
    func poll() async -> Duration {
        let generation = self.generation
        let issued: IssuedInvite
        do {
            issued = try await daemon.issueInvite()
        } catch {
            guard self.generation == generation else { return Self.pollInterval }
            let failure = Self.status(for: error)
            // Polled every couple of seconds, so only a new failure is logged.
            if case .failed = failure, failure != status {
                log.error("Fetching a pairing code failed: \(String(describing: error), privacy: .private)")
            }
            status = failure
            return Self.pollInterval
        }
        guard self.generation == generation else { return Self.pollInterval }
        // A count that fell means the daemon restarted, which is not a pairing.
        if let pairingCount, issued.pairingCount > pairingCount {
            log.notice("A phone redeemed the pairing code")
            phonePairedAt = .now
        }
        pairingCount = issued.pairingCount
        let next: Duration
        if case .live(let shown, let expiresAt) = status, shown == issued.invite {
            next = Self.nextPoll(expiresAt: expiresAt)
        } else {
            status = .live(issued.invite, expiresAt: issued.expiresAt)
            next = Self.nextPoll(expiresAt: issued.expiresAt)
        }
        // Each poll, so a failed list recovers and the list never goes stale.
        await listPhones()
        return next
    }

    /// A list asked for before a revoke is dropped, so a revoked phone
    /// never shows again.
    private func listPhones() async {
        let generation = self.generation
        do {
            let listed = try await daemon.listPhones()
            guard self.generation == generation else { return }
            phones = .listed(listed)
        } catch {
            guard self.generation == generation else { return }
            // Polled every couple of seconds, so only a new failure is logged.
            if phones != .failed {
                log.error("Listing paired phones failed: \(String(describing: error), privacy: .private)")
            }
            phones = .failed
        }
    }

    /// The daemon registers IssueInvite only while the relay runs, so
    /// unimplemented means the relay is off. Unavailable means the daemon is
    /// not listening at all. Any other error's detail is logged, not shown.
    nonisolated static func status(for error: any Error) -> Status {
        switch error as? DaemonFailure {
        case .unimplemented: return .relayOff
        case .unavailable: return .daemonOff
        default: return .failed
        }
    }

    nonisolated static func nextPoll(expiresAt: Date, now: Date = .now) -> Duration {
        let untilExpiry = Duration.seconds(expiresAt.timeIntervalSince(now))
        return max(minimumPoll, min(pollInterval, untilExpiry))
    }

    /// The daemon reads the pairing setting only at start, so the restart is
    /// what applies it.
    func turn(on: Bool) async {
        targetIsOn = on
        defer { targetIsOn = nil }
        // The code goes at once, so nobody scans it while pairing turns off.
        beginRestart()
        do {
            try await daemon.setPairing(on)
        } catch {
            log.error(
                "Turning phone pairing \(on ? "on" : "off", privacy: .public) failed: \(error.localizedDescription, privacy: .private)"
            )
            actionError = "Aria couldn’t turn phone pairing \(on ? "on" : "off"). Try again."
            status = .loading
            await poll()
            return
        }
        actionError = nil
        await restart()
        // The daemon also reports the relay as off when pairing is on but its
        // port or pairing file is unusable.
        if on, status == .relayOff {
            log.error("Phone pairing is on but the relay did not start")
            actionError = "Phone pairing is on but couldn’t start. Run `aria doctor` in Terminal to see why."
        }
    }

    /// The daemon also ends the code on screen, so polls already in flight
    /// are dropped and the next one shows a new code.
    func revoke() async {
        generation += 1
        do {
            try await daemon.revokePhones()
            actionError = nil
        } catch {
            log.error("Revoking phones failed: \(String(describing: error), privacy: .private)")
            actionError = Self.revokeFailure(for: error)
        }
        await poll()
        await listPhones()
    }

    /// The code on screen stays, for your other phones.
    func revoke(_ phone: PairedPhone) async {
        generation += 1
        do {
            try await daemon.revokePhone(phone.fingerprint)
            actionError = nil
        } catch {
            log.error("Revoking a phone failed: \(String(describing: error), privacy: .private)")
            actionError = Self.revokePhoneFailure(for: error)
        }
        await listPhones()
    }

    func revoke(_ watch: PairedWatch) async {
        generation += 1
        do {
            try await daemon.revokeWatch(watch.fingerprint)
            actionError = nil
        } catch {
            log.error("Revoking a watch failed: \(String(describing: error), privacy: .private)")
            actionError = Self.revokeWatchFailure(for: error)
        }
        await listPhones()
    }

    nonisolated static func revokeFailure(for error: any Error) -> String {
        if error as? DaemonFailure == .refused(.durabilityUnconfirmed) {
            return "Your phones are revoked only until Aria restarts. Try again."
        }
        return "Aria couldn’t revoke the phones. Try again."
    }

    nonisolated static func revokePhoneFailure(for error: any Error) -> String {
        if error as? DaemonFailure == .refused(.durabilityUnconfirmed) {
            return "Your iPhone is revoked only until Aria restarts. Try again."
        }
        return "Aria couldn’t revoke your iPhone. Try again."
    }

    nonisolated static func revokeWatchFailure(for error: any Error) -> String {
        if error as? DaemonFailure == .refused(.durabilityUnconfirmed) {
            return "Aria couldn’t save the change. If your Apple Watch reappears after Aria restarts, revoke it again."
        }
        return "Aria couldn’t revoke your Apple Watch. Try again."
    }

    /// The poller refuses a restart while it is already starting or stopping
    /// Aria. The setting is saved by then, so it applies on the next start.
    private func restart() async {
        beginRestart()
        do {
            try await poller.restart()
        } catch StatusPoller.RestartFailure.busy {
            log.notice("Restart deferred: Aria is busy")
            actionError = "Aria is busy. The change applies when it next starts."
        } catch {
            log.error("Restart failed: \(error.localizedDescription, privacy: .private)")
            actionError =
                (error as? StatusPoller.RestartFailure)?.localizedDescription ?? "Something went wrong. Try again."
        }
        status = .loading
        await poll()
    }

    private func beginRestart() {
        generation += 1
        status = .restarting
    }

    /// The general pasteboard is the only one the phone's paste field can
    /// reach, and it syncs through Universal Clipboard. The concealed marker
    /// is a hint clipboard managers may ignore, so the code is also wiped
    /// when it expires, unless something else was copied since.
    func copy(_ invite: PairingInvite, until wipeAt: Date) {
        guard let text = invite.url?.absoluteString, Pasteboard.copyConcealed(text) else { return }
        let pasteboard = NSPasteboard.general
        let copied = pasteboard.changeCount
        Task {
            try? await Task.sleep(for: .seconds(max(0, wipeAt.timeIntervalSinceNow)))
            if pasteboard.changeCount == copied {
                pasteboard.clearContents()
            }
        }
    }
}
