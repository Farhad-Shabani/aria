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
            state.apply(snapshot, now: now)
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
        panel.show(state.inkRuns(now: now), at: placement)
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
    /// How strongly the ghost shows against the app's own text.
    private static let ink = 0.4
    /// Font size as a fraction of caret height, for apps that report no font.
    private static let caretToFontSize = 0.83

    private struct StyledPlacement {
        let placement: Aria_Daemon_V1_Placement
        let screens: [CGRect]
        let styledText: GhostText
    }

    private var panel: NSPanel?
    private var styled: StyledPlacement?
    private let text = GhostTextView()

    func show(_ runs: [GhostState.InkRun], at placement: Aria_Daemon_V1_Placement) {
        let screens = NSScreen.screens.map(\.frame)
        guard let style = self.style(for: placement, screens: screens) else {
            hide()
            return
        }
        text.content = style.styledText.attributedString(for: runs)
        let layout = style.styledText.layout
        let windowFrame = layout.windowFrame
        text.drawRect = layout.drawRect
        let panel = self.panel ?? CaretPanel(content: text)
        self.panel = panel
        if panel.frame != windowFrame {
            panel.setFrame(windowFrame, display: false)
            text.frame = NSRect(origin: .zero, size: windowFrame.size)
        }
        text.needsDisplay = true
        if !panel.isVisible {
            panel.orderFrontRegardless()
        }
    }

    private func style(
        for placement: Aria_Daemon_V1_Placement,
        screens: [CGRect]
    ) -> StyledPlacement? {
        if let styled,
            styled.placement == placement,
            styled.screens == screens
        {
            return styled
        }
        guard let primary = screens.first else { return nil }
        let caret = Self.rect(placement.caret)
        guard GhostLayout.isValidCaret(caret) else { return nil }
        let font = Self.font(placement, caretHeight: caret.size.height)
        guard
            let layout = GhostLayout(
                caret: caret,
                field: placement.hasField ? Self.rect(placement.field) : nil,
                primaryScreenHeight: primary.height,
                screens: screens,
                ascender: font.ascender,
                descender: font.descender
            )
        else { return nil }
        let next = StyledPlacement(
            placement: placement,
            screens: screens,
            styledText: GhostText(font: font, layout: layout, ink: Self.ink)
        )
        self.styled = next
        return next
    }

    /// Instant, never faded: a lingering ghost reads as text that landed.
    func hide() {
        panel?.orderOut(nil)
    }

    private static func font(_ placement: Aria_Daemon_V1_Placement, caretHeight: CGFloat) -> NSFont {
        if placement.fontSize.isFinite, placement.fontSize > 0,
            let font = NSFont(name: placement.fontName, size: placement.fontSize)
        {
            return font
        }
        return .systemFont(ofSize: caretHeight * caretToFontSize)
    }

    private static func rect(_ rect: Aria_Daemon_V1_Rect) -> CGRect {
        CGRect(x: rect.x, y: rect.y, width: rect.width, height: rect.height)
    }
}

/// Text drawn from the top-left with no insets, so the first line meets the caret exactly.
private final class GhostTextView: NSView {
    var content = NSAttributedString()
    var drawRect: CGRect = .zero

    override var isFlipped: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        content.draw(with: drawRect, options: [.usesLineFragmentOrigin, .truncatesLastVisibleLine])
    }
}
