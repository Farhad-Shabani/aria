import SwiftUI

/// A meter's latest level, 0 to 1. Its drawing reads it every frame, so a
/// new level needs no redraw of the view around it.
@MainActor
final class LiveLevel {
    var value: Float = 0
}

/// Steps the motion once per frame. Not observable on purpose: it changes
/// while the view draws, and observing it would redraw in a loop.
@MainActor
final class RibbonModel {
    private(set) var motion = RibbonMotion()
    private var lastFrame: Date?
    private var press: Date?

    func outline(at date: Date, state: PillState, level: Float) -> Path {
        if case .recording(let since, _) = state, since != press {
            // A new press starts from silence, not from the last one's motion.
            motion = RibbonMotion()
            press = since
            lastFrame = date
        }
        let dt = lastFrame.map { date.timeIntervalSince($0) } ?? 0
        lastFrame = date
        switch state {
        case .recording:
            motion.listen(to: Double(level), for: dt)
        case .transcribing:
            motion.transcribe(for: dt)
        default:
            break
        }
        return motion.outline
    }
}

/// The voice while recording and the sweep while transcribing, as one
/// ribbon, so its motion carries across from one stage to the next.
struct Ribbon: View {
    let state: PillState
    let level: LiveLevel
    /// Shown only while recording; the sweep after it is the machine's.
    let voice: VoiceEmphasis?
    /// The waves fade until a voice is loud enough to hear.
    let isTooQuiet: Bool
    /// `nil` draws at the screen's rate.
    var frameInterval: Double?

    @State private var model = RibbonModel()

    // Moves under Reduce Motion too: it is the only sign the mic hears you.
    var body: some View {
        TimelineView(.animation(minimumInterval: frameInterval)) { context in
            draw(model.outline(at: context.date, state: state, level: level.value))
        }
        .frame(width: RibbonTuning.width, height: RibbonTuning.height)
        .animation(.easeInOut(duration: 0.3), value: voice)
        .animation(OverlayStyle.tooQuietFade, value: isTooQuiet)
    }

    private func draw(_ outline: Path) -> some View {
        let isRecording = state.isRecording
        let isTyped = isRecording && voice == .typed
        let tint = isTyped ? OverlayStyle.typedVoiceTint : state.tint
        let opacity =
            if !isRecording {
                1.0
            } else if isTooQuiet {
                OverlayStyle.tooQuietVoiceOpacity
            } else {
                switch voice {
                case .typed: 1.0
                case .keptOut: OverlayStyle.keptOutVoiceOpacity
                case nil: OverlayStyle.unjudgedVoiceOpacity
                }
            }
        return
            outline
            .fill(tint)
            .stroke(tint, style: StrokeStyle(lineWidth: RibbonTuning.lineWidth, lineJoin: .round))
            .shadow(color: isTyped ? OverlayStyle.typedVoiceHalo : .clear, radius: OverlayStyle.typedVoiceHaloRadius)
            .opacity(opacity)
    }
}
