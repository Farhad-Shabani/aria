import AppKit

@MainActor
final class RecordingCaretController {
    private var state = RecordingCaretState()
    private lazy var tip = RecordingCaretView()
    private lazy var panel = makePanel(tip)
    private let makePanel: (NSView) -> CaretPanel
    private var expiry: Task<Void, Never>?

    init(makePanel: @escaping (NSView) -> CaretPanel = { CaretPanel(content: $0) }) { self.makePanel = makePanel }

    deinit {
        expiry?.cancel()
    }

    func start(events: DaemonEvents) {
        events.onRecordingCaret { [weak self] update in
            self?.apply(update)
        }
        events.onDictation { [weak self] event in
            self?.apply(event)
        }
    }

    func apply(_ event: Aria_Daemon_V1_DictationEvent?) {
        state.apply(event)
        if state.frame == nil, expiry != nil { hide() }
    }

    func apply(_ update: Aria_Daemon_V1_RecordingCaret) {
        let previous = state.frame
        state.apply(update, screens: NSScreen.screens.lazy.map { $0.frame })
        guard state.frame != previous else { return }
        guard let frame = state.frame else {
            hide()
            return
        }
        // Window origins snap to whole points, even on Retina displays.
        let window = frame.integral
        if panel.frame != window { panel.setFrame(window, display: false) }
        tip.tintRect = frame.offsetBy(dx: -window.minX, dy: -window.minY)
        if !panel.isVisible { panel.orderFrontRegardless() }
        guard expiry == nil else { return }
        expiry = Task { [weak self] in
            while let deadline = self?.state.deadline {
                try? await Task.sleep(until: deadline, clock: .continuous)
                guard !Task.isCancelled, let self else { return }
                state.expire(now: .now)
                if state.frame == nil { hide() }
            }
        }
    }

    private func hide() {
        expiry?.cancel()
        expiry = nil
        if panel.isVisible { panel.orderOut(nil) }
    }
}

private final class RecordingCaretView: NSView {
    var tintRect: CGRect = .zero {
        didSet {
            if oldValue != tintRect { needsDisplay = true }
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        let red = NSColor.systemRed
        let tint = NSGradient(
            colors: [red, red, red.withAlphaComponent(0)],
            atLocations: [0, 0.3, 1],
            colorSpace: .sRGB
        )
        let rect = backingAlignedRect(
            tintRect,
            options: [.alignMinXNearest, .alignMinYInward, .alignWidthNearest, .alignHeightNearest]
        )
        let radius = rect.width / 2
        tint?.draw(in: NSBezierPath(roundedRect: rect, xRadius: radius, yRadius: radius), angle: 90)
    }
}
