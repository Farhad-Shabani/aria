import SwiftUI
import XCTest

@testable import Aria

final class MarkMotionTests: XCTestCase {
    private let frame = 1.0 / 60

    private func advanced(_ motion: MarkMotion, _ stage: MarkStage, for seconds: Double, level: Double = 0)
        -> MarkMotion
    {
        var motion = motion
        for _ in 0..<Int((seconds / frame).rounded()) {
            motion.advance(stage, level: level, dt: frame)
        }
        return motion
    }

    private func ribbon(_ figure: MarkFigure) -> Path? {
        if case .ribbon(let upper, let lower) = figure { RibbonMotion.band(upper: upper, lower: lower) } else { nil }
    }

    func testRestingMarkSwaysAndComesBack() {
        let start = ribbon(advanced(MarkMotion(), .rest, for: frame).figure)
        let swayed = ribbon(advanced(MarkMotion(), .rest, for: 1.7).figure)
        let back = ribbon(advanced(MarkMotion(), .rest, for: 2 * .pi / MarkTuning.sway.rate).figure)
        XCTAssertNotEqual(start, swayed)
        XCTAssertEqual(back?.boundingRect.minY ?? 0, start?.boundingRect.minY ?? 1, accuracy: 0.05)
    }

    func testStillMarkDoesNotSway() {
        XCTAssertEqual(ribbon(MarkMotion.still(.rest)), ribbon(MarkMotion.resting))
    }

    func testRestingRibbonSpansTheRingsChord() {
        let (upper, lower) = RibbonMotion.currents(phase: 0, share: { _ in MarkMotion.restShare }, geometry: .mark)
        let inner = MarkTuning.radius - MarkTuning.ring / 2
        for end in [upper.first!, upper.last!, lower.first!, lower.last!] {
            let reach = hypot(end.x - MarkTuning.center, MarkTuning.center + MarkTuning.shift - MarkTuning.center)
            XCTAssertEqual(reach, inner, accuracy: 1e-9)
        }
    }

    func testSmallRibbonSpansTheHeavierRingsChord() {
        let (upper, lower) = RibbonMotion.currents(
            phase: 0, share: { _ in MarkMotion.restShare }, geometry: .smallMark)
        let inner = MarkTuning.outer - SmallMark.ringWidth
        let middle = RibbonGeometry.smallMark.middle
        for end in [upper.first!, upper.last!, lower.first!, lower.last!] {
            XCTAssertEqual(hypot(end.x - MarkTuning.center, middle - MarkTuning.center), inner, accuracy: 1e-9)
        }
    }

    func testSmallRibbonStaysUnderTheRing() {
        let (upper, lower) = RibbonMotion.currents(
            phase: 0, share: { _ in MarkMotion.restShare }, geometry: .smallMark)
        for point in upper + lower {
            let reach = hypot(point.x - MarkTuning.center, point.y - MarkTuning.center) + SmallMark.ribbonEdge / 2
            XCTAssertLessThanOrEqual(reach, MarkTuning.outer)
        }
    }

    func testListeningBarsClearTheRingByAPointInTheMenuBar() {
        let ringInner = MarkTuning.outer - SmallMark.ringWidth
        for bar in SmallMark.bars {
            for corner in [CGPoint(x: bar.minX, y: bar.minY), CGPoint(x: bar.maxX, y: bar.maxY)] {
                let reach = hypot(corner.x - MarkTuning.center, corner.y - MarkTuning.center)
                XCTAssertLessThanOrEqual(reach, ringInner - SmallMark.point)
            }
        }
    }

    func testRestingRibbonIsTheLogosWave() {
        let (upper, _) = RibbonMotion.currents(phase: 0, share: { _ in MarkMotion.restShare }, geometry: .mark)
        let baseline = MarkTuning.center + MarkTuning.shift - MarkTuning.spread / 2
        let deepest = upper.map { abs($0.y - baseline) }.max() ?? 0
        XCTAssertLessThanOrEqual(deepest, MarkTuning.restHeight + 1e-9)
        XCTAssertGreaterThan(deepest, MarkTuning.restHeight * 0.8)
    }

    func testPressStartsFromTheRestingWave() {
        var motion = MarkMotion()
        motion.advance(.listening, level: 0, dt: 0)
        XCTAssertEqual(motion.ribbon.height, MarkMotion.restShare, accuracy: 1e-9)
    }

    func testSilenceSettlesNearlyFlatAndVoiceRaisesIt() {
        let quiet = advanced(MarkMotion(), .listening, for: 1)
        let loud = advanced(MarkMotion(), .listening, for: 1, level: 1)
        XCTAssertLessThan(quiet.ribbon.height, MarkMotion.restShare)
        XCTAssertEqual(loud.ribbon.height, RibbonVoice.mark.reach, accuracy: 0.05)
    }

    func testDeliveryBendsTheLineIntoTheCheck() {
        let listened = advanced(MarkMotion(), .listening, for: 0.5, level: 0.6)
        let delivered = advanced(listened, .done, for: MarkTuning.settle + MarkTuning.bend + 0.1)
        guard case .line(let points, let width) = delivered.figure else {
            return XCTFail("a delivered mark draws a line")
        }
        for (point, check) in zip(points, MarkTuning.check) {
            XCTAssertEqual(point.x, check.x, accuracy: 1e-9)
            XCTAssertEqual(point.y, check.y, accuracy: 1e-9)
        }
        XCTAssertEqual(width, MarkTuning.checkWidth, accuracy: 1e-9)
    }

    func testReturnUnbendsThenRegrowsTheLogo() {
        let delivered = advanced(MarkMotion(), .done, for: 2)
        let unbent = advanced(delivered, .rest, for: MarkTuning.unbend - frame)
        guard case .line(let points, _) = unbent.figure else {
            return XCTFail("the check unbends as a line")
        }
        // Nearly unbent: much closer to the line than to the check.
        for ((point, flat), check) in zip(zip(points, MarkTuning.line), MarkTuning.check) {
            XCTAssertLessThan(abs(point.y - flat.y), abs(check.y - flat.y) / 4)
        }
        let rested = advanced(delivered, .rest, for: MarkTuning.unbend + MarkTuning.regrow + 0.1)
        guard let band = ribbon(rested.figure), let logo = ribbon(MarkMotion.resting) else {
            return XCTFail("the mark returns to its ribbon")
        }
        // Swaying, but at the logo's size.
        XCTAssertEqual(band.boundingRect.width, logo.boundingRect.width, accuracy: 0.5)
        XCTAssertEqual(band.boundingRect.height, logo.boundingRect.height, accuracy: 1)
    }

    func testRestWithoutDeliveryStartsAsTheLogo() {
        let cancelled = advanced(advanced(MarkMotion(), .listening, for: 0.5, level: 1), .rest, for: frame)
        guard let band = ribbon(cancelled.figure), let logo = ribbon(MarkMotion.resting) else {
            return XCTFail("a mark at rest draws the logo")
        }
        XCTAssertEqual(band.boundingRect.minY, logo.boundingRect.minY, accuracy: 0.1)
        XCTAssertEqual(band.boundingRect.maxY, logo.boundingRect.maxY, accuracy: 0.1)
    }

    func testReduceMotionShowsTheLogoOrTheCheck() {
        guard case .line(let points, _) = MarkMotion.still(.done) else {
            return XCTFail("a delivered still mark is the check")
        }
        XCTAssertEqual(points, MarkTuning.check)
        guard case .ribbon = MarkMotion.still(.listening) else {
            return XCTFail("a still mark otherwise is the logo")
        }
    }
}
