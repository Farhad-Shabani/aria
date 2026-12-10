import SwiftUI

/// Setup's background: the website's sea under a dark sky. The sea shows
/// in full only at the start and the end. Between them it rests as a low,
/// still horizon that moves only to answer news or to sway while the person
/// reads aloud.
struct SetupSea: View {
    enum Mood {
        case arriving
        case resting
        case returning

        var amplitude: Double {
            switch self {
            case .arriving: 1
            case .resting: 0
            case .returning: 0.55
            }
        }

        /// Resting, the horizon sits low, under every step's content.
        var horizon: Double { self == .resting ? 0.8 : 0.76 }
        /// How much water shows below the horizon line, 0 to 1.
        var presence: Double { self == .resting ? 0 : 1 }
    }

    let mood: Mood
    /// Share of setup done, 0 to 1. The water brightens as setup goes on.
    let progress: Double
    var news: HorizonLine.News?
    /// Whether the person is reading aloud, which sways the horizon.
    var isListening = false

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.controlActiveState) private var activeState
    @State private var hasRisen = false
    @State private var isAnswering = false

    /// Half the website's swell speed: a window in view all the time needs a slower sea than a page.
    private static let pace = 0.5
    private static let started = Date.now

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30, paused: isStill)) {
            context in
            let seconds = context.date.timeIntervalSince(Self.started)
            SeaCanvas(
                time: reduceMotion ? 0 : seconds * Self.pace,
                amplitude: hasRisen ? mood.amplitude : 0,
                horizon: mood.horizon,
                presence: mood.presence,
                tide: progress,
                sway: isListening && !reduceMotion ? 1 : 0,
                seconds: seconds,
                news: reduceMotion ? nil : news,
                now: context.date)
        }
        .animation(reduceMotion ? nil : .easeInOut(duration: 2.4), value: mood)
        .animation(reduceMotion ? nil : .easeInOut(duration: 1.2), value: progress)
        .animation(reduceMotion ? nil : .easeInOut(duration: Self.settle), value: isListening)
        .overlay { SeaGrain(horizon: mood.horizon) }
        .background(BrandColor.deep)
        .ignoresSafeArea()
        .accessibilityHidden(true)
        .onAppear {
            withAnimation(reduceMotion ? nil : .easeOut(duration: 2.8)) { hasRisen = true }
        }
        .task(id: Answer(news: news, isListening: isListening)) { await answer() }
    }

    private static let settle = 1.2

    /// A resting sea draws flat lines, so time has nothing to move unless the horizon answers news or sways.
    private var isStill: Bool {
        reduceMotion || activeState == .inactive || (mood == .resting && !isAnswering)
    }

    /// Keeps time running while the horizon answers, and for as long as it
    /// takes to settle afterwards.
    private func answer() async {
        if isListening {
            isAnswering = true
            return
        }
        let left = news.map { HorizonLine.newsDuration - Date.now.timeIntervalSince($0.at) } ?? 0
        let running = max(left, isAnswering ? Self.settle : 0)
        guard running > 0 else { return }
        isAnswering = true
        do { try await Task.sleep(for: .seconds(running)) } catch { return }
        isAnswering = false
    }
}

private struct Answer: Equatable {
    let news: HorizonLine.News?
    let isListening: Bool
}

private struct SeaCanvas: View, Animatable {
    let time: Double
    var amplitude: Double
    var horizon: Double
    var presence: Double
    var tide: Double
    var sway: Double
    let seconds: Double
    let news: HorizonLine.News?
    let now: Date

    nonisolated var animatableData:
        AnimatablePair<AnimatablePair<Double, Double>, AnimatablePair<AnimatablePair<Double, Double>, Double>>
    {
        get { AnimatablePair(AnimatablePair(amplitude, horizon), AnimatablePair(AnimatablePair(presence, tide), sway)) }
        set {
            amplitude = newValue.first.first
            horizon = newValue.first.second
            presence = newValue.second.first.first
            tide = newValue.second.first.second
            sway = newValue.second.second
        }
    }

    /// Samples per stroke. Each stroke takes one color, which is cheaper than a gradient per segment.
    private static let runLength = 6

    var body: some View {
        Canvas { context, size in
            drawSky(in: &context, size: size)
            let lines = SeaSurface.lines(in: size, at: time, amplitude: amplitude, horizon: horizon)
            for line in lines { draw(line, in: &context, width: size.width) }
        }
    }

    private func drawSky(in context: inout GraphicsContext, size: CGSize) {
        let sky = Gradient(stops: [
            .init(color: BrandColor.deep.color, location: 0),
            .init(color: BrandColor.haze.color, location: horizon),
            .init(color: BrandColor.deep.color, location: 1),
        ])
        context.fill(
            Path(CGRect(origin: .zero, size: size)),
            with: .linearGradient(sky, startPoint: .zero, endPoint: CGPoint(x: 0, y: size.height)))
        let y = size.height * horizon
        let haze = Gradient(colors: [.clear, BrandColor.silver.color.opacity(0.035), .clear])
        context.fill(
            Path(CGRect(x: 0, y: y - 40, width: size.width, height: 60)),
            with: .linearGradient(haze, startPoint: CGPoint(x: 0, y: y - 40), endPoint: CGPoint(x: 0, y: y + 20)))
    }

    private func draw(_ line: SeaSurface.Line, in context: inout GraphicsContext, width: Double) {
        let lift = 0.8 + 0.4 * tide
        let shown = presence + (1 - presence) * exp(-line.depth * 9)
        let horizonLine = (1 - presence) * 0.24 * exp(-line.depth * 6)
        // Only the far line answers news; the water below it keeps its own motion.
        let answers = line.depth == 0 && (sway > 0 || news != nil)
        let shapes = line.samples.map { sample in
            answers
                ? HorizonLine.shape(
                    atX: sample.point.x, width: width, seconds: seconds, sway: sway, news: news, now: now)
                : (lift: 0, glow: 0)
        }
        var start = 0
        while start < line.samples.count - 1 {
            let end = min(start + Self.runLength, line.samples.count - 1)
            let run = line.samples[start...end]
            let brightness = min(1, run.map(\.brightness).reduce(0, +) / Double(run.count) * lift)
            let glow = shapes[start...end].map(\.glow).max() ?? 0
            let water = BrandColor.slate.mixed(with: .silver, by: brightness).mixed(with: .glow, by: glow)
            var path = Path()
            path.addLines(zip(run, shapes[start...end]).map { CGPoint(x: $0.point.x, y: $0.point.y - $1.lift) })
            let opacity = max(min(1, brightness * shown + horizonLine + (answers ? 0.1 * sway : 0)), glow * 0.9)
            context.stroke(
                path, with: .color(water.color.opacity(opacity)),
                style: StrokeStyle(lineWidth: line.width, lineCap: .round))
            start = end
        }
    }
}
