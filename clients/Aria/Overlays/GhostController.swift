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

    private let events: DaemonEvents
    private let panel = GhostPanel()
    private var state = GhostState()
    private var expiry: Task<Void, Never>?
    private var fading: Task<Void, Never>?

    init(events: DaemonEvents) {
        self.events = events
    }

    /// The caller starts the stream once every overlay has registered.
    func start() {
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
            try? await Task.sleep(for: .seconds(GhostState.expiry))
            guard !Task.isCancelled, let self else { return }
            state.expire(now: ProcessInfo.processInfo.systemUptime)
            render()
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
        let primaryScreenHeight: CGFloat
        let font: NSFont
        let layout: GhostLayout
        let paragraph: NSParagraphStyle
    }

    private var panel: NSPanel?
    private var styled: StyledPlacement?
    private let text = GhostTextView()

    func show(_ runs: [GhostState.InkRun], at placement: Aria_Daemon_V1_Placement) {
        guard let primary = NSScreen.screens.first else { return }
        let style = self.style(for: placement, primaryScreenHeight: primary.frame.height)
        let content = NSMutableAttributedString()
        for run in runs {
            content.append(
                NSAttributedString(
                    string: run.text,
                    attributes: [
                        .font: style.font,
                        .foregroundColor: NSColor.labelColor.withAlphaComponent(Self.ink * run.ink),
                        .paragraphStyle: style.paragraph,
                        .baselineOffset: style.layout.baselineOffset,
                    ]
                ))
        }
        text.content = content
        let panel = self.panel ?? makePanel()
        self.panel = panel
        if panel.frame != style.layout.frame {
            panel.setFrame(style.layout.frame, display: false)
            text.frame = NSRect(origin: .zero, size: style.layout.frame.size)
        }
        text.needsDisplay = true
        if !panel.isVisible {
            panel.orderFrontRegardless()
        }
    }

    private func style(
        for placement: Aria_Daemon_V1_Placement,
        primaryScreenHeight: CGFloat
    ) -> StyledPlacement {
        if let styled,
            styled.placement == placement,
            styled.primaryScreenHeight == primaryScreenHeight
        {
            return styled
        }
        let caret = Self.rect(placement.caret)
        let font = Self.font(placement, caretHeight: caret.height)
        let layout = GhostLayout(
            caret: caret,
            field: placement.hasField ? Self.rect(placement.field) : nil,
            primaryScreenHeight: primaryScreenHeight,
            ascender: font.ascender,
            descender: font.descender
        )
        let paragraph = NSMutableParagraphStyle()
        paragraph.firstLineHeadIndent = layout.firstLineIndent
        paragraph.minimumLineHeight = layout.lineHeight
        paragraph.maximumLineHeight = layout.lineHeight
        paragraph.lineBreakMode = .byWordWrapping
        let next = StyledPlacement(
            placement: placement,
            primaryScreenHeight: primaryScreenHeight,
            font: font,
            layout: layout,
            paragraph: paragraph
        )
        self.styled = next
        return next
    }

    /// Instant, never faded: a lingering ghost reads as text that landed.
    func hide() {
        panel?.orderOut(nil)
    }

    private func makePanel() -> NSPanel {
        let panel = NSPanel(
            contentRect: .zero,
            styleMask: [.borderless, .nonactivatingPanel],
            backing: .buffered,
            defer: false
        )
        panel.isOpaque = false
        panel.backgroundColor = .clear
        panel.hasShadow = false
        panel.ignoresMouseEvents = true
        panel.level = .statusBar
        panel.collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .transient, .ignoresCycle]
        panel.animationBehavior = .none
        panel.becomesKeyOnlyIfNeeded = true
        // Screen readers would announce words that are not in the field.
        panel.setAccessibilityElement(false)
        panel.contentView = text
        return panel
    }

    private static func font(_ placement: Aria_Daemon_V1_Placement, caretHeight: CGFloat) -> NSFont {
        if placement.fontSize > 0, let font = NSFont(name: placement.fontName, size: placement.fontSize) {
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

    override var isFlipped: Bool { true }

    override func draw(_ dirtyRect: NSRect) {
        content.draw(with: bounds, options: [.usesLineFragmentOrigin])
    }
}
