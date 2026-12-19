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
            // Typing can resume in the same recording.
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
        // A wide rectangle can cover the next character instead of the insertion bar.
        let center = caret.width <= Self.width ? caret.x + caret.width / 2 : caret.x
        let bottom = CaretCoordinates.appKitBottom(
            accessibilityTop: caret.y, height: caret.height, primaryScreenHeight: primary.height)
        let tip = CGPoint(x: caret.x, y: bottom)
        guard
            let screen = screens.first(where: {
                $0.contains(tip) && caret.height <= $0.height
            })
        else { return }
        let height = min(Self.maximumHeight, (caret.height / 3).rounded(.down))
        guard height > 0 else { return }
        let x = min(max(center - Self.width / 2, screen.minX), screen.maxX - Self.width)
        let frame = CGRect(x: x, y: bottom, width: Self.width, height: height)
        guard screen.contains(frame) else { return }
        // A lost hide mustn't leave the tip on screen.
        position = (frame, now + .milliseconds(750))
    }

    mutating func expire(now: ContinuousClock.Instant) {
        guard let deadline, now >= deadline else { return }
        position = nil
    }
}
