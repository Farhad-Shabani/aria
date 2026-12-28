import SwiftUI

/// The ribbon and the typing line share one slot, so a press never jumps as the
/// mic gives way to the machine. A glyph is its own size, as on the board.
private let markWidth = RibbonTuning.width
private let markHeight = RibbonTuning.height
/// The pill's usual padding, and the narrower inset that lets the start
/// app's icon fill the pill's rounded end without making it taller.
private let pillPadding: CGFloat = 9
private let startAppInset: CGFloat = 5
private let startAppSize = markHeight + 2 * (pillPadding - startAppInset)

/// A mark and, where there is something to read, a word for it.
struct StatusPillView: View {
    let pill: Pill
    let level: LiveLevel
    @ObservedObject var glass: GlassLookModel

    @AppStorage(GlassSetting.enabledKey) private var isGlassEnabled = GlassSetting.isEnabledByDefault
    @Environment(\.accessibilityReduceTransparency) private var reduceTransparency
    @Environment(\.colorSchemeContrast) private var contrast

    var body: some View {
        let state = pill.state
        let label = pill.label
        let showsGlass = GlassSetting.showsGlass(
            isEnabled: isGlassEnabled, reduceTransparency: reduceTransparency,
            increaseContrast: contrast == .increased)
        let look = showsGlass ? glass.look : nil
        HStack(spacing: 7) {
            PillMark(
                state: state, level: level, voice: pill.voice, capturedOn: pill.capturedOn,
                isTooQuiet: pill.isTooQuiet)
            if label != nil || state.since != nil {
                HStack(spacing: 4) {
                    if let label {
                        Text(label)
                    }
                    if label != nil, state.since != nil {
                        Text("·")
                    }
                    // The hint takes the clock's place: the faint ribbon
                    // still moves, so the recording reads as running.
                    if pill.isTooQuiet {
                        Text(Pill.tooQuiet)
                            .foregroundStyle(GlassStyle.dimInk(on: look))
                            .transition(.opacity)
                    } else if let since = state.since {
                        Text(since, style: .timer)
                            .transition(.opacity)
                    }
                }
                .animation(OverlayStyle.tooQuietFade, value: pill.isTooQuiet)
                .font(OverlayStyle.labelFont)
                .monospacedDigit()
                .glassInk()
                .padding(.trailing, 4)
            }
        }
        .padding(.vertical, state.showsStartApp ? startAppInset : pillPadding)
        .padding(.leading, state.showsStartApp ? startAppInset : pillPadding)
        .padding(.trailing, pillPadding)
        .background {
            let floor = ZStack {
                FloorGlow(isLit: pill.glows)
                if state.showsVocabulary, let vocabulary = pill.vocabulary {
                    VocabularyRim(readiness: vocabulary).transition(.opacity.animation(RimTuning.fade))
                }
            }
            if let look {
                GlassCapsule.Under(look: look, model: glass, floor: floor)
            } else {
                Frost.capsule(floor: floor)
            }
        }
        .overlay {
            if let look { GlassCapsule.Over(look: look) }
        }
        .environment(\.glassLook, look)
        .animation(.easeInOut(duration: GlassStyle.crossfade), value: look)
        .padding(.top, GlassStyle.shadowAbove)
        .padding(.bottom, GlassStyle.shadowBelow)
    }
}

/// The rim's motion. A load's length is unknown until it ends, so the
/// line slows toward `loadingReach` and finishes when the names are ready.
private enum RimTuning {
    static let loadingReach = 0.85
    static let loading = Animation.timingCurve(0.15, 0.7, 0.3, 1, duration: 4.0)
    static let finish = Animation.easeOut(duration: 0.2)
    /// How the rim comes and goes with its press.
    static let fade = Animation.easeOut(duration: 0.2)
}

/// The lower half of the pill's rim while a press's project names load or
/// are ready. It draws in left to right while they load and finishes the
/// moment they are ready. Names already ready draw it in one quick pass.
private struct VocabularyRim: View {
    let readiness: VocabularyReadiness

    @State private var drawn = 0.0
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.glassLook) private var look

    var body: some View {
        let edge = look == nil ? OverlayStyle.frostEdgeWidth : GlassStyle.rimWidth
        LowerRim(inset: edge + OverlayStyle.vocabularyRimWidth / 2)
            .trim(from: 0, to: reduceMotion ? 1 : drawn)
            .stroke(
                OverlayStyle.vocabularyTint,
                style: StrokeStyle(lineWidth: OverlayStyle.vocabularyRimWidth, lineCap: .round)
            )
            .shadow(color: OverlayStyle.vocabularyHalo, radius: OverlayStyle.vocabularyHaloRadius)
            .glassMark()
            .opacity(
                readiness == .ready ? OverlayStyle.vocabularyReadyOpacity : OverlayStyle.vocabularyLoadingOpacity
            )
            .animation(RimTuning.finish, value: readiness)
            .onAppear { draw(to: readiness) }
            .onChange(of: readiness) { _, readiness in draw(to: readiness) }
            .accessibilityLabel(readiness.accessibilityLabel)
    }

    private func draw(to readiness: VocabularyReadiness) {
        switch readiness {
        case .loading:
            withAnimation(RimTuning.loading) { drawn = RimTuning.loadingReach }
        case .ready:
            withAnimation(RimTuning.finish) { drawn = 1 }
        }
    }
}

/// The capsule's outline from the middle of its left end, down and along
/// its floor, up to the middle of its right end, `inset` inside the edge.
private struct LowerRim: Shape {
    let inset: CGFloat

    func path(in rect: CGRect) -> Path {
        let radius = rect.height / 2 - inset
        let left = rect.minX + inset
        let right = rect.maxX - inset
        let floor = rect.maxY - inset
        var path = Path()
        path.move(to: CGPoint(x: left, y: rect.midY))
        path.addArc(
            tangent1End: CGPoint(x: left, y: floor), tangent2End: CGPoint(x: rect.midX, y: floor), radius: radius)
        path.addArc(
            tangent1End: CGPoint(x: right, y: floor), tangent2End: CGPoint(x: right, y: rect.midY), radius: radius)
        path.addLine(to: CGPoint(x: right, y: rect.midY))
        return path
    }
}

/// The glow's shape and motion. Heights are shares of the pill's height,
/// widths of its width.
private enum GlowTuning {
    /// How far up the glow reaches before it fades out.
    static let reach = 0.38
    /// How far out to each side it reaches from the middle of the floor.
    static let spread = 0.75
    /// Brightness and lift at the top of the rise, over their resting 1.
    static let peakBrightness = 1.35
    static let peakLift = 1.15
    /// Seconds to rise, to settle back to rest, and to go out.
    static let riseTime = 0.6
    static let settleTime = 2.0
    static let fadeTime = 0.3
}

private struct GlowFrame {
    var brightness: Double
    var lift: Double
}

/// Light rising from the pill's floor while Aria works on a chat. It lifts
/// past rest and settles, so it draws the eye once and then stays quiet. A
/// chat is known a beat after the pill appears, so its glow rises in late.
private struct FloorGlow: View {
    let isLit: Bool

    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        // Reduce Motion fades the glow in and out without rising or sinking.
        let rest = GlowFrame(brightness: 1, lift: 1)
        let peak = reduceMotion ? rest : GlowFrame(brightness: GlowTuning.peakBrightness, lift: GlowTuning.peakLift)
        let out = GlowFrame(brightness: 0, lift: reduceMotion ? 1 : 0)
        KeyframeAnimator(initialValue: isLit ? rest : out, trigger: isLit) { frame in
            // A fraction of 1 spans the whole shape, so `reach` is the share
            // of the height. Dividing by it in the x scale leaves `spread` of the width.
            EllipticalGradient(
                colors: [
                    OverlayStyle.chatGlow.opacity(OverlayStyle.chatGlowOpacity * frame.brightness),
                    OverlayStyle.chatGlow.opacity(0),
                ],
                center: .bottom,
                endRadiusFraction: GlowTuning.reach
            )
            .scaleEffect(x: GlowTuning.spread / GlowTuning.reach, y: frame.lift, anchor: .bottom)
        } keyframes: { _ in
            KeyframeTrack(\.brightness) {
                if isLit {
                    CubicKeyframe(peak.brightness, duration: GlowTuning.riseTime)
                    CubicKeyframe(rest.brightness, duration: GlowTuning.settleTime)
                } else {
                    CubicKeyframe(out.brightness, duration: GlowTuning.fadeTime)
                }
            }
            KeyframeTrack(\.lift) {
                if isLit {
                    CubicKeyframe(peak.lift, duration: GlowTuning.riseTime)
                    CubicKeyframe(rest.lift, duration: GlowTuning.settleTime)
                } else {
                    CubicKeyframe(out.lift, duration: GlowTuning.fadeTime)
                }
            }
        }
    }
}

struct PillMark: View {
    let state: PillState
    let level: LiveLevel
    var voice: VoiceEmphasis?
    var capturedOn: CapturedOn?
    var isTooQuiet = false

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.glassLook) private var look

    var body: some View {
        // The app leads, as in the system's own activity pills. Its icon
        // keeps its own colors over bright glass.
        HStack(spacing: 6) {
            if case .recording(_, let startApp?) = state, let app = startApp.app {
                StartAppIcon(app: app)
            }
            mark.glassMark()
        }
    }

    @ViewBuilder private var mark: some View {
        switch state {
        case .recording, .transcribing:
            // One branch, so the ribbon's motion carries across the hand-off.
            HStack(spacing: 6) {
                if case .recording = state, let capturedOn {
                    Glyph(name: capturedOn.symbol, tint: GlassStyle.dimInk(on: look))
                        .accessibilityLabel(capturedOn.accessibilityLabel)
                }
                Ribbon(state: state, level: level, voice: voice, isTooQuiet: isTooQuiet)
            }
        case .delivering:
            ProgressView()
                .progressViewStyle(TypingStyle(tint: state.tint, shouldReduceMotion: reduceMotion))
                .accessibilityHidden(true)
        case .delivered(.copied, _), .replied(copied: true):
            Glyph(name: "doc.on.clipboard", tint: state.tint)
        case .delivered(.inHistory, _):
            Glyph(name: "clock.arrow.circlepath", tint: state.tint)
        case .delivered(.notTyped, _):
            Glyph(name: "text.badge.xmark", tint: state.tint)
        case .delivered, .replied:
            Glyph(name: "checkmark", tint: state.tint)
        case .cancelled:
            Glyph(name: "xmark", tint: state.tint)
                .accessibilityHidden(true)
        case .undone:
            Glyph(name: "arrow.uturn.backward", tint: state.tint)
                .accessibilityHidden(true)
        case .undoRefused:
            Glyph(name: "text.alignleft", tint: state.tint)
                .accessibilityHidden(true)
        case .interrupted:
            Glyph(name: "hand.raised", tint: state.tint)
        case .excluded:
            Glyph(name: "nosign", tint: state.tint)
        case .noTextField:
            Glyph(name: "character.cursor.ibeam", tint: state.tint)
        case .noSpeech:
            HStack(spacing: 2) {
                Capsule().frame(width: 2)
                Capsule().frame(width: 6)
                Capsule().frame(width: 2)
            }
            .frame(height: 2)
            .foregroundStyle(state.tint)
            .accessibilityHidden(true)
        case .returnDropped:
            Glyph(name: "return", tint: state.tint)
        case .preparingAsk:
            ProgressView()
                .controlSize(.small)
                .tint(state.tint)
                .accessibilityHidden(true)
        case .asking:
            // The symbol Mac apps use for work an AI model is doing.
            let sparkles = Glyph(name: "sparkles", tint: state.tint)
            if reduceMotion {
                sparkles
            } else {
                sparkles.phaseAnimator([false, true]) { glyph, expanded in
                    glyph.scaleEffect(expanded ? 1.25 : 1)
                } animation: { _ in
                    .easeInOut(duration: 1.4)
                }
            }
        case .noReply:
            Glyph(name: "bubble.left", tint: state.tint, font: OverlayStyle.outlineGlyphFont)
                .accessibilityHidden(true)
        case .failed:
            Glyph(name: "exclamationmark.circle", tint: state.tint, font: OverlayStyle.outlineGlyphFont)
                .accessibilityHidden(true)
        }
    }
}

struct TypingStyle: ProgressViewStyle {
    let tint: Color
    let shouldReduceMotion: Bool

    func makeBody(configuration: Configuration) -> some View {
        TypingSweep(style: self)
    }

    func line(at elapsed: TimeInterval) -> some View {
        let period = 1.6
        let phase = shouldReduceMotion ? 0.5 : (elapsed / period + 0.5).truncatingRemainder(dividingBy: 1)
        return Capsule()
            .fill(tint.opacity(0.3))
            .overlay {
                LinearGradient(colors: [.clear, tint, .clear], startPoint: .leading, endPoint: .trailing)
                    .offset(x: (phase * 2 - 1) * markWidth)
            }
            .clipShape(Capsule())
            .frame(width: markWidth, height: 1.5)
    }
}

private struct TypingSweep: View {
    let style: TypingStyle
    @State private var start = Date()

    var body: some View {
        TimelineView(.animation(paused: style.shouldReduceMotion)) { context in
            style.line(at: context.date.timeIntervalSince(start))
        }
    }
}

extension PillState {
    fileprivate var showsVocabulary: Bool {
        switch self {
        case .recording, .transcribing: true
        default: false
        }
    }

    fileprivate var showsStartApp: Bool {
        if case .recording(_, let startApp?) = self { return startApp.app != nil }
        return false
    }
}

/// The app queued words wait for, by its own icon.
private struct StartAppIcon: View {
    let app: InstalledApp

    var body: some View {
        Image(nsImage: app.icon)
            .resizable()
            .frame(width: startAppSize, height: startAppSize)
            .accessibilityLabel(app.name)
    }
}

private struct Glyph: View {
    let name: String
    let tint: Color
    var font: Font = OverlayStyle.glyphFont

    var body: some View {
        Image(systemName: name)
            .font(font)
            .foregroundStyle(tint)
            .frame(width: markHeight, height: markHeight)
    }
}
