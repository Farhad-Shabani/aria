import SwiftUI
import XCTest

@testable import Aria

extension GlassPane.Brightness {
    /// Over white, before any sheen or selection on top.
    fileprivate var peak: Double { Double(scale + lift) }
}

@MainActor
final class PaneInkTests: XCTestCase {
    /// Over a white page, at the middle of the search field, where the sheen still shows.
    private static let ground = lit(
        GlassPane.ground.peak,
        by: PaneSheen.strength * Double(1 - PaletteBarMetrics.headerHeight / 2 / (PaneSheen.depth * Glow.reach)))
    private static let selections = [
        lit(GlassPane.ground.peak, by: LitSelection.Light.onPane.top),
        // A row's one line sits at its middle.
        lit(
            GlassPane.clearerGround.peak,
            by: (LitSelection.Light.onGlassRow.top + LitSelection.Light.onGlassRow.bottom) / 2),
    ]

    func testTextReadsOverTheBrightestGlass() {
        for ink in [PaneInk.dim.resolve, PaneInk.placeholder.resolve, PaneFailure().resolve] {
            XCTAssertGreaterThanOrEqual(contrast(of: ink, on: Self.ground), 4.5)
            for selection in Self.selections {
                XCTAssertGreaterThanOrEqual(contrast(of: ink, on: selection, isHighlighted: true), 4.5)
            }
        }
    }

    func testTextOnAChipReadsOverTheBrightestGlass() {
        for (ground, isHighlighted) in [(Self.ground, false)] + Self.selections.map({ ($0, true) }) {
            let chip = blend(PaneInk.chip.resolve, over: ground, isHighlighted: isHighlighted)[1]
            XCTAssertGreaterThanOrEqual(
                contrast(of: PaneInk.onChip.resolve, on: chip, isHighlighted: isHighlighted), 4.5)
        }
    }

    func testStrongInkIsNeverFainter() {
        var strong = EnvironmentValues()
        strong.usesStrongInk = true
        for ink in [PaneInk.dim, .placeholder, .onChip, .mark, .chip, .selection] {
            let plain = ink.resolve(in: EnvironmentValues()).resolve(in: EnvironmentValues()).opacity
            XCTAssertGreaterThan(ink.resolve(in: strong).resolve(in: strong).opacity, plain)
        }
    }

    private static func lit(_ ground: Double, by white: Double) -> Double { ground + (1 - ground) * white }

    /// The contrast of a style's color over a gray ground.
    private func contrast(
        of resolve: (EnvironmentValues) -> Color, on ground: Double, isHighlighted: Bool = false
    ) -> Double {
        let color = blend(resolve, over: ground, isHighlighted: isHighlighted)
        return (luminance(color) + 0.05) / (luminance([ground, ground, ground]) + 0.05)
    }

    private func blend(
        _ resolve: (EnvironmentValues) -> Color, over ground: Double, isHighlighted: Bool
    ) -> [Double] {
        var environment = EnvironmentValues()
        environment.isOnPaneHighlight = isHighlighted
        let color = resolve(environment).resolve(in: environment)
        return [color.red, color.green, color.blue].map {
            Double($0) * Double(color.opacity) + ground * (1 - Double(color.opacity))
        }
    }

    private func luminance(_ color: [Double]) -> Double {
        let linear = color.map { $0 <= 0.04045 ? $0 / 12.92 : pow(($0 + 0.055) / 1.055, 2.4) }
        return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
    }
}
