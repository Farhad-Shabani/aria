import AppKit

/// Draws the words streaming has not typed yet as faint text at the caret
/// of the field they will land in.
@MainActor
final class GhostController {
    static let enabledKey = "ghostTextEnabled"
    static let isEnabledByDefault = true
    /// A delivered segment may leave paced or deferred words in the ghost,
    /// so only these stages clear it.
    private static let clearingStages: [Aria_Daemon_V1_DictationStage] = [
        .segmentQueued, .delivered, .failed, .cancelled,
    ]
    private static let redrawInterval: Duration = .milliseconds(16)

    private let panel = GhostPanel()
    private var state = GhostState()
    private var expiry: Task<Void, Never>?
    private var fading: Task<Void, Never>?

    deinit {
        expiry?.cancel()
        fading?.cancel()
    }

    /// The caller starts the stream once every overlay has registered.
    func start(events: DaemonEvents) {
        UserDefaults.standard.register(defaults: [Self.enabledKey: Self.isEnabledByDefault])
        state.setEnabled(UserDefaults.standard.bool(forKey: Self.enabledKey))
        events.onGhost { [weak self] snapshot in
            guard let self else { return }
            let now = ProcessInfo.processInfo.systemUptime
            state.reducesMotion = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
            state.apply(
                snapshot, now: now,
                inNotes: NSWorkspace.shared.frontmostApplication?.bundleIdentifier == "com.apple.Notes",
                measuringWith: panel.advance
            )
            scheduleExpiry()
            render()
        }
        // Stages are never dropped, so they clear the ghost even when its
        // empty update is lost.
        events.onDictation { [weak self] event in
            guard let self else { return }
            if let event, !Self.clearingStages.contains(event.stage) { return }
            state.clear()
            render()
        }
        NotificationCenter.default.addObserver(
            forName: UserDefaults.didChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self else { return }
                guard self.state.setEnabled(UserDefaults.standard.bool(forKey: Self.enabledKey)) else { return }
                self.render()
            }
        }
    }

    private func scheduleExpiry() {
        expiry?.cancel()
        guard state.placement != nil else { return }
        expiry = Task { [weak self] in
            while let remaining = self?.state.remainingExpiry(now: ProcessInfo.processInfo.systemUptime) {
                try? await Task.sleep(for: .seconds(max(remaining, 0.001)))
                guard !Task.isCancelled, let self else { return }
                state.expire(now: ProcessInfo.processInfo.systemUptime)
                render()
            }
        }
    }

    private func render() {
        fading?.cancel()
        let now = ProcessInfo.processInfo.systemUptime
        guard state.isVisible(now: now), let placement = state.placement else {
            expiry?.cancel()
            panel.hide()
            return
        }
        panel.show(
            state.inkRuns(now: now), at: placement, isNotes: state.isNotes, isRightToLeft: state.isRightToLeft,
            tracking: state.tracking)
        if state.isFading(now: now) {
            fading = Task { [weak self] in
                try? await Task.sleep(for: Self.redrawInterval)
                guard !Task.isCancelled, let self else { return }
                state.reducesMotion = NSWorkspace.shared.accessibilityDisplayShouldReduceMotion
                render()
            }
        }
    }
}

/// A click-through window over the other app. It never takes focus, so
/// typing keeps going to the field below.
@MainActor
private final class GhostPanel {
    private struct StyleKey: Equatable {
        let placement: Aria_Daemon_V1_Placement
        let screens: [CGRect]
        let isNotes: Bool
        let isRightToLeft: Bool
    }

    private var panel: NSPanel?
    private var cached: (key: StyleKey, style: GhostText)?
    private let text = GhostTextView()

    func advance(of text: String) -> CGFloat? {
        cached?.style.advance(of: text)
    }

    func show(
        _ runs: [GhostState.InkRun], at placement: Aria_Daemon_V1_Placement, isNotes: Bool, isRightToLeft: Bool,
        tracking: CGFloat
    ) {
        guard let style = style(for: placement, isNotes: isNotes, isRightToLeft: isRightToLeft) else {
            hide()
            return
        }
        let windowFrame = style.layout.windowFrame
        let panel = self.panel ?? CaretPanel(content: text)
        self.panel = panel
        if panel.frame != windowFrame {
            panel.setFrame(windowFrame, display: false)
            text.frame = NSRect(origin: .zero, size: windowFrame.size)
        }
        text.preview = (style, runs, tracking)
        if !panel.isVisible {
            panel.orderFrontRegardless()
        }
    }

    private func style(
        for placement: Aria_Daemon_V1_Placement, isNotes: Bool, isRightToLeft: Bool
    ) -> GhostText? {
        let screens = NSScreen.screens.map(\.frame)
        let key = StyleKey(
            placement: placement, screens: screens, isNotes: isNotes, isRightToLeft: isRightToLeft)
        if let cached, cached.key == key { return cached.style }
        guard
            let style = GhostText(
                placement: placement, screens: screens, isNotes: isNotes, isRightToLeft: isRightToLeft)
        else { return nil }
        cached = (key, style)
        return style
    }

    /// Instant, never faded: a lingering ghost reads as text that landed.
    func hide() {
        panel?.orderOut(nil)
        text.preview = nil
    }
}

/// Text drawn from the top with no insets, so the first line meets the caret exactly.
private final class GhostTextView: NSView {
    var preview: (style: GhostText, runs: [GhostState.InkRun], tracking: CGFloat)? {
        didSet { needsDisplay = true }
    }

    override var isFlipped: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        guard let (style, runs, tracking) = preview else { return }
        let content = style.attributedString(for: runs, tracking: tracking)
        content.draw(with: style.layout.drawRect, options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine])
    }
}
