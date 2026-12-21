import AppKit
import Combine

/// Light glass with dark ink over a bright backdrop, or smoked glass with
/// light ink over anything else.
enum GlassLook {
    case bright
    case dark

    /// Brightness runs 0 to 1. Only a near-white backdrop gets the bright
    /// look, since the marks are tinted for dark glass and fade over a
    /// mid-tone. A reading between the thresholds keeps the current look, so
    /// a backdrop near the flip doesn't flicker.
    func next(luma: Double) -> GlassLook {
        luma > 0.7 ? .bright : luma < 0.6 ? .dark : self
    }
}

/// Follows the backdrop's brightness, holding each look for a moment so
/// video behind the pill doesn't flip it on every frame.
struct GlassLookSwitch {
    static let hold: TimeInterval = 0.6

    private(set) var look: GlassLook
    private var switchedAt: Date?
    private var latest: Double?

    init(look: GlassLook) {
        self.look = look
    }

    /// Returns when to call `settle`, if the look this reading asks for has to
    /// wait out the hold.
    mutating func read(luma: Double, at now: Date) -> Date? {
        latest = luma
        return settle(at: now)
    }

    /// Switches to the look the latest reading asks for, once the hold is
    /// over. Returns when to call again, or nil when nothing waits.
    mutating func settle(at now: Date) -> Date? {
        guard let latest else { return nil }
        let wanted = look.next(luma: latest)
        guard wanted != look else { return nil }
        if let switchedAt {
            let free = switchedAt.addingTimeInterval(Self.hold)
            if now < free { return free }
        }
        look = wanted
        switchedAt = now
        return nil
    }
}

@MainActor
final class GlassLookModel: ObservableObject {
    @Published private(set) var look: GlassLook = .dark

    private var rule = GlassLookSwitch(look: .dark)
    private var settling: Task<Void, Never>?

    func read(luma: Double) {
        follow(rule.read(luma: luma, at: Date()))
    }

    private func follow(_ wait: Date?) {
        settling?.cancel()
        settling = nil
        if look != rule.look { look = rule.look }
        guard let wait else { return }
        settling = Task { [weak self] in
            try? await Task.sleep(for: .seconds(max(0, wait.timeIntervalSinceNow)))
            // A cancelled sleep wakes at once.
            guard !Task.isCancelled, let self else { return }
            follow(rule.settle(at: Date()))
        }
    }
}
