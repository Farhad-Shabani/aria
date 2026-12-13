import SwiftUI

/// Every number that shapes and moves the ribbon. The logo in `MarkMotion`
/// also uses the wave shape, breath, flow and sweep constants.
/// `RibbonVoice` sets how a ribbon follows the voice.
enum RibbonTuning {
    // Shape: the logo's two currents, drawn small.

    /// Slot the ribbon draws in, in points.
    static let width: CGFloat = 26
    static let height: CGFloat = 12
    /// Baseline between the two currents, in points from the top.
    static let middle = 6.0
    /// Gap between the currents' baselines, in points. The second current's
    /// `phaseGap` makes the drawn gap swing around it; too large a
    /// `maxHeight` lets the currents cross.
    static let spread = 3.2
    /// Wave height at full share, in points.
    static let maxHeight = 3.4
    /// Waves across the slot.
    static let periods = 1.5
    /// How far the second current runs behind the first, in radians.
    static let phaseGap = 0.9
    static let segmentCount = 28
    /// Outline stroke, in points. Softens the ribbon's edge.
    static let lineWidth: CGFloat = 1.6

    // Recording.

    /// Most of the full height the spring may draw, overshoot included.
    static let heightCap = 1.08
    /// Share the ribbon keeps in silence, so it never lies dead flat.
    static let breathFloor = 0.06
    /// Extra share the silent ribbon breathes up to.
    static let breathSwing = 0.06
    /// Seconds per breath in silence.
    static let breathPeriod = 4.0
    /// Flow speed at rest, in radians per second.
    static let baseSpeed = 3.2
    /// Seconds per integration step. Smaller is steadier.
    static let simStep = 1.0 / 240
    /// Longest frame gap integrated, in seconds, so a stall never leaps.
    static let maxFrameGap = 0.1

    // Sweep: transcribing flattens the wave into a line, left to right.

    /// Seconds for the flat edge to cross the ribbon once.
    static let sweepPeriod = 1.05
    /// Half-width of the soft edge, as a share of the ribbon's length.
    static let sweepSoftness = 0.18
    /// Wave height ahead of the flat edge, as a share of the voice's reach.
    static let sweepHeight = 0.8
    /// Flow speed while transcribing, in radians per second.
    static let sweepSpeed = 5.12
    /// Seconds to blend from the recording's last height into the sweep.
    static let handOff = 0.35
    /// Share of each lap the wave takes to grow back after the line, so a
    /// new lap never snaps from flat to full.
    static let sweepRegrow = 0.25
}

/// How a ribbon follows the microphone.
struct RibbonVoice: Equatable, Sendable {
    /// Seconds for the level to rise toward a louder voice.
    let attack: Double
    /// Seconds for the level to fall toward a quieter voice.
    let release: Double
    /// Spring pull toward the level. Higher is snappier.
    let stiffness: Double
    /// Spring damping. Lower is bouncier.
    let dampingRatio: Double
    /// Share of the full height the loudest voice raises the ribbon to.
    let reach: Double
    /// Extra flow speed at full height, in radians per second.
    let energySpeed: Double

    /// The pill is small and glanced at, so it follows each syllable.
    static let pill = RibbonVoice(
        attack: 0.015, release: 0.12, stiffness: 550, dampingRatio: 0.72, reach: 1, energySpeed: 3.2)
}

/// Where a ribbon is drawn: the pill's small slot, or the logo's ring.
/// The motion is the same in both; only the drawing scales.
struct RibbonGeometry: Equatable, Sendable {
    /// Left end and length of the ribbon, in points.
    var left: Double
    var width: Double
    /// Baseline between the two currents, in points from the top.
    var middle: Double
    /// Gap between the currents' baselines, in points.
    var spread: Double
    /// Wave height at full share, in points.
    var maxHeight: Double
    var segmentCount: Int

    static let pill = RibbonGeometry(
        left: 0,
        width: Double(RibbonTuning.width),
        middle: RibbonTuning.middle,
        spread: RibbonTuning.spread,
        maxHeight: RibbonTuning.maxHeight,
        segmentCount: RibbonTuning.segmentCount
    )
}

/// The ribbon's motion, as plain numbers: no view, no clock, no audio.
struct RibbonMotion: Equatable, Sendable {
    private let voice: RibbonVoice
    /// The voice after the attack and release follower, 0 to 1.
    private(set) var level = 0.0
    /// The spring's height, as a share of `maxHeight`.
    private(set) var height = 0.0
    private var velocity = 0.0
    /// Where the waves are along their travel, in radians.
    private(set) var phase = 0.0
    /// Seconds since the press began, for the breath.
    private(set) var clock = 0.0
    /// The height transcribing starts from.
    private var handOffHeight = 0.0
    /// Seconds spent transcribing, or nil while recording.
    private(set) var sweptFor: Double?

    /// A ribbon still at `height`, a share of `maxHeight`. The pill starts
    /// flat; the logo starts from its resting wave.
    init(height: Double = 0, voice: RibbonVoice = .pill) {
        self.voice = voice
        self.height = height
    }

    /// Follows the microphone for `dt` seconds.
    mutating func listen(to input: Double, for dt: Double) {
        sweptFor = nil
        var remaining = min(max(dt, 0), RibbonTuning.maxFrameGap)
        let damping = 2 * voice.dampingRatio * voice.stiffness.squareRoot()
        while remaining > 0 {
            let step = min(RibbonTuning.simStep, remaining)
            let rising = input > level
            let settle = rising ? voice.attack : voice.release
            level += (input - level) * (1 - exp(-step / settle))
            let goal = max(voice.reach * level, Self.breath(at: clock))
            velocity += (voice.stiffness * (goal - height) - damping * velocity) * step
            height += velocity * step
            // Decreasing, so the crests travel left to right.
            phase -= (RibbonTuning.baseSpeed + voice.energySpeed * clamp(height, 0, 1)) * step
            clock += step
            remaining -= step
        }
    }

    /// Runs the transcribing sweep for `dt` seconds, picking up where recording left off.
    mutating func transcribe(for dt: Double) {
        let elapsed = min(max(dt, 0), RibbonTuning.maxFrameGap)
        if sweptFor == nil {
            handOffHeight = clamp(height, 0, RibbonTuning.heightCap)
            sweptFor = 0
        }
        sweptFor = (sweptFor ?? 0) + elapsed
        phase -= RibbonTuning.sweepSpeed * elapsed
    }

    /// The wave's height at `p` along the ribbon, as a share of `maxHeight`:
    /// 0 to `heightCap`, since the spring may overshoot.
    func share(at p: Double) -> Double {
        guard let sweptFor else { return clamp(height, 0, RibbonTuning.heightCap) }
        let blend = smoothstep(0, RibbonTuning.handOff, sweptFor)
        return mix(handOffHeight, sweepShare(p, elapsed: sweptFor), blend)
    }

    /// The silent ribbon's share at `t` seconds into a press.
    static func breath(at t: Double) -> Double {
        let wave = 0.5 + 0.5 * sin(2 * .pi * t / RibbonTuning.breathPeriod)
        return RibbonTuning.breathFloor + RibbonTuning.breathSwing * wave
    }

    /// The sweep's share at `p`: flat behind the moving edge, waving ahead of
    /// it. Each lap ends flat, so the wave grows back before the edge returns.
    func sweepShare(_ p: Double, elapsed: Double) -> Double {
        let softness = RibbonTuning.sweepSoftness
        let lap = (elapsed / RibbonTuning.sweepPeriod).truncatingRemainder(dividingBy: 1)
        let edge = lap * (1 + 2 * softness) - softness
        let regrown = smoothstep(0, RibbonTuning.sweepRegrow, lap)
        return voice.reach * RibbonTuning.sweepHeight * regrown * smoothstep(edge - softness, edge + softness, p)
    }

    /// Both currents' points. They read one share, so they rise and fall together.
    static func currents(
        phase: Double,
        share: (Double) -> Double,
        geometry: RibbonGeometry = .pill
    ) -> (upper: [CGPoint], lower: [CGPoint]) {
        func current(_ index: Int) -> [CGPoint] {
            let side = index == 0 ? -1.0 : 1.0
            let baseline = geometry.middle + side * geometry.spread / 2
            return (0...geometry.segmentCount).map { step in
                let p = Double(step) / Double(geometry.segmentCount)
                let wave = sin(2 * .pi * RibbonTuning.periods * p + phase + Double(index) * RibbonTuning.phaseGap)
                let y = baseline - geometry.maxHeight * share(p) * sin(.pi * p) * wave
                return CGPoint(x: geometry.left + geometry.width * p, y: y)
            }
        }
        return (current(0), current(1))
    }

    var outline: Path {
        Self.outline(phase: phase, share: share(at:))
    }

    /// The ribbon as one closed band between its two currents.
    static func outline(phase: Double, share: (Double) -> Double, geometry: RibbonGeometry = .pill) -> Path {
        let (upper, lower) = currents(phase: phase, share: share, geometry: geometry)
        return band(upper: upper, lower: lower)
    }

    static func band(upper: [CGPoint], lower: [CGPoint]) -> Path {
        Path { path in
            path.addLines(upper + lower.reversed())
            path.closeSubpath()
        }
    }
}

func clamp(_ value: Double, _ low: Double, _ high: Double) -> Double {
    min(max(value, low), high)
}

func smoothstep(_ edge0: Double, _ edge1: Double, _ x: Double) -> Double {
    let k = clamp((x - edge0) / (edge1 - edge0), 0, 1)
    return k * k * (3 - 2 * k)
}

func mix(_ a: Double, _ b: Double, _ k: Double) -> Double {
    a + (b - a) * k
}
