import SwiftUI

/// What a step does, drawn in hairlines on the card's top edge. Every drawing
/// shares one stroke and one pace, so the steps read as a set.
/// Mint marks only the step's own news: the install filling, a phone pairing.
struct StepDrawing: View {
    enum Subject: Equatable {
        case engines
        /// How far the install has come, 0 to 1.
        case install(Double)
        /// Brighter and taller while the person reads aloud.
        case voice(isListening: Bool)
        case phone(isPaired: Bool)
    }

    let subject: Subject
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.controlActiveState) private var activeState

    private static let stroke: CGFloat = 1.4

    /// The strengths of ink every drawing picks from, so they weigh alike.
    private enum Ink {
        static let lit = 0.85
        static let mid = 0.5
        static let faint = 0.3
        static let trace = 0.16
    }
    private static let started = Date.now

    var body: some View {
        TimelineView(.animation(minimumInterval: 1.0 / 30, paused: isPaused)) { context in
            let seconds = reduceMotion ? 0.8 : context.date.timeIntervalSince(Self.started)
            Canvas { context, size in
                let origin = CGPoint(
                    x: (size.width - SetupMetrics.drawingSize.width) / 2,
                    y: (size.height - SetupMetrics.drawingSize.height) / 2)
                context.translateBy(x: origin.x, y: origin.y)
                draw(in: &context, at: seconds)
            }
        }
        .frame(width: SetupMetrics.drawingSize.width, height: SetupMetrics.drawingSize.height)
        .accessibilityHidden(true)
    }

    /// The voice ribbon holds still: the horizon moves for it.
    private var isPaused: Bool {
        if case .voice = subject { return true }
        return reduceMotion || activeState == .inactive
    }

    private func draw(in context: inout GraphicsContext, at seconds: Double) {
        let flow = CGFloat(seconds * 6.5)
        switch subject {
        case .engines: drawEngines(in: &context, flow: flow)
        case .install(let fraction):
            // The currents and the ring sit left of center, so this shifts them to the middle.
            context.translateBy(x: 22, y: 0)
            drawInstall(fraction, in: &context, flow: flow)
        case .voice(let isListening): drawVoice(isListening: isListening, in: &context)
        case .phone(let isPaired): drawPhone(isPaired: isPaired, in: &context, flow: flow)
        }
    }

    /// Two currents to choose between; the chosen one is lit.
    private func drawEngines(in context: inout GraphicsContext, flow: CGFloat) {
        context.stroke(current(y: 30, height: 6, shift: 0), with: ink(Ink.lit), style: flowing(flow))
        context.stroke(current(y: 54, height: 6, shift: 1.6), with: ink(Ink.faint), style: flowing(flow * 0.7))
    }

    /// Models flowing into a ring that fills as the install runs.
    private func drawInstall(_ fraction: Double, in context: inout GraphicsContext, flow: CGFloat) {
        for (offset, opacity) in [(-12.0, Ink.faint), (0, Ink.mid), (12, Ink.faint)] {
            var path = Path()
            path.move(to: CGPoint(x: 14, y: 42 + offset))
            path.addCurve(
                to: CGPoint(x: 96, y: 42), control1: CGPoint(x: 50, y: 42 + offset),
                control2: CGPoint(x: 70, y: 42))
            context.stroke(path, with: ink(opacity), style: flowing(flow))
        }
        let ring = Path(ellipseIn: CGRect(x: 102, y: 12, width: 60, height: 60))
        context.stroke(ring, with: ink(Ink.trace), lineWidth: Self.stroke)
        context.stroke(
            Path { path in
                path.addArc(
                    center: CGPoint(x: 132, y: 42), radius: 30, startAngle: .degrees(-90),
                    endAngle: .degrees(-90 + 360 * fraction), clockwise: false)
            },
            with: .color(BrandColor.glow.color), style: StrokeStyle(lineWidth: Self.stroke, lineCap: .round))
        context.stroke(
            current(x: 114, width: 36, y: 43, height: 3, shift: 0), with: ink(Ink.lit), lineWidth: Self.stroke)
        context.stroke(
            current(x: 118, width: 27, y: 49, height: 2, shift: 0.4), with: ink(Ink.mid), lineWidth: Self.stroke)
    }

    private func drawVoice(isListening: Bool, in context: inout GraphicsContext) {
        let swell = isListening ? 16.0 : 11.0
        for strand in 0..<5 {
            let offset = Double(strand - 2) / 2
            let ribbon = Path { path in
                for step in 0...60 {
                    let x = 17 + 186 * Double(step) / 60
                    let bell = exp(-pow(x - 110, 2) / (2 * 39 * 39))
                    let y =
                        42 + bell * swell * sin(x * 0.088 + offset * 0.8) * (1 - abs(offset) * 0.45)
                        + offset * (1.7 + bell * 4.2)
                    if step == 0 { path.move(to: CGPoint(x: x, y: y)) } else { path.addLine(to: CGPoint(x: x, y: y)) }
                }
            }
            let weight = strand == 2 ? Ink.lit : strand.isMultiple(of: 2) ? Ink.trace : Ink.mid
            context.stroke(
                ribbon, with: ink(weight * (isListening ? 1 : 0.7)), lineWidth: strand == 2 ? Self.stroke : 1)
        }
    }

    private func drawPhone(isPaired: Bool, in context: inout GraphicsContext, flow: CGFloat) {
        let phone = Path(roundedRect: CGRect(x: 30, y: 16, width: 30, height: 52), cornerRadius: 7)
        context.stroke(phone, with: ink(Ink.lit), lineWidth: Self.stroke)
        let screen = Path(roundedRect: CGRect(x: 136, y: 18, width: 58, height: 38), cornerRadius: 4)
        context.stroke(screen, with: ink(Ink.lit), lineWidth: Self.stroke)
        var stand = Path()
        stand.move(to: CGPoint(x: 156, y: 66))
        stand.addLine(to: CGPoint(x: 174, y: 66))
        context.stroke(stand, with: ink(Ink.lit), style: StrokeStyle(lineWidth: Self.stroke, lineCap: .round))
        let color: GraphicsContext.Shading = isPaired ? .color(BrandColor.glow.color) : ink(Ink.mid)
        context.stroke(current(x: 70, width: 56, y: 38, height: 3, shift: 0), with: color, style: flowing(flow))
        context.stroke(
            current(x: 70, width: 56, y: 46, height: 2, shift: 1), with: isPaired ? color : ink(Ink.faint),
            style: flowing(flow * 0.8))
    }

    private func ink(_ opacity: Double) -> GraphicsContext.Shading {
        .color(BrandColor.ink.color.opacity(opacity))
    }

    /// Dashes that travel along the line, as words or models moving.
    private func flowing(_ flow: CGFloat) -> StrokeStyle {
        StrokeStyle(lineWidth: Self.stroke, lineCap: .round, dash: [3, 7], dashPhase: reduceMotion ? 0 : -flow)
    }

    private func current(
        x: CGFloat = 16, width: CGFloat = 188, y: CGFloat, height: Double, shift: Double
    ) -> Path {
        Path { path in
            for step in 0...48 {
                let share = Double(step) / 48
                let point = CGPoint(
                    x: x + width * share,
                    y: y + height * sin(.pi * share) * sin(3 * .pi * share + shift))
                if step == 0 { path.move(to: point) } else { path.addLine(to: point) }
            }
        }
    }
}
