import CoreGraphics

struct RecordingCaretState {
    private static let width: CGFloat = 2
    private static let maximumHeight: CGFloat = 7

    private var recordingID: UInt64?
    private var position: (frame: CGRect, deadline: ContinuousClock.Instant)?

    var frame: CGRect? { position?.frame }
    var deadline: ContinuousClock.Instant? { position?.deadline }

    mutating func apply(_ event: Aria_Daemon_V1_DictationEvent?) {
        switch event?.stage {
        case .recording:
            recordingID = event?.recordingID
        case .transcribing, .delivering, .delivered, .cancelled, .failed, nil:
            recordingID = nil
        case .segmentQueued:
            // The field lost focus or gained a selection. It can still come back.
            break
        default:
            return
        }
        position = nil
    }

    mutating func apply(
        _ update: Aria_Daemon_V1_RecordingCaret,
        screens: some Collection<CGRect>,
        now: ContinuousClock.Instant = .now
    ) {
        guard update.recordingID != 0, update.recordingID == recordingID else { return }
        position = nil
        let caret = update.caret
        guard update.hasCaret, let primary = screens.first,
            caret.width.isFinite, caret.width >= 0,
            caret.x.isFinite, caret.y.isFinite, caret.height.isFinite, caret.height > 0
        else { return }
        // A wider rectangle describes the following character, not the insertion bar.
        let center = caret.width <= Self.width ? caret.x + caret.width / 2 : caret.x
        let top = primary.height - caret.y
        let bottom = top - caret.height
        guard
            let screen = screens.first(where: {
                $0.minX <= caret.x && caret.x < $0.maxX && top > $0.minY && bottom < $0.maxY
                    && caret.height <= $0.height
            })
        else { return }
        let height = min(Self.maximumHeight, (caret.height / 3).rounded(.down))
        guard height > 0 else { return }
        let x = min(max(center - Self.width / 2, screen.minX), screen.maxX - Self.width)
        let frame = CGRect(x: x, y: bottom, width: Self.width, height: height)
        guard screen.contains(frame) else { return }
        // A hide can be dropped. Allow three 250 ms refresh intervals before clearing the last position.
        position = (frame, now + .milliseconds(750))
    }

    mutating func expire(now: ContinuousClock.Instant) {
        guard let deadline, now >= deadline else { return }
        position = nil
    }
}
