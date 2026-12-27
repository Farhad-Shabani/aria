import SwiftUI
import XCTest

@testable import Aria

@MainActor
final class PaneInkTests: XCTestCase {
    func testLightTextReadsOverSmokedGlassOnWhite() {
        let glass = GlassPane(.dark)
        let ground = Double(glass.ground.scale + glass.ground.lift)
        let row = Double(glass.row.scale + glass.row.lift)
        func lit(at depth: CGFloat) -> Double {
            let fade = Double(depth / (PaneSheen.depth * Glow.reach))
            return ground + (1 - ground) * PaneSheen.strength(in: .dark) * (1 - fade)
        }
        let selection = LitSelection.Surface.pane.light(in: .dark).top
        checkInk(.dark, on: lit(at: PaletteBarMetrics.listInset + PaletteBarMetrics.pillHeight / 2))
        // Code can scroll up to here before the page fades out.
        checkInk(.dark, on: lit(at: PaletteBarMetrics.barHeight + PaletteBarMetrics.listInset), holdsCode: true)
        checkInk(.dark, on: ground + (1 - ground) * selection, selected: true, holdsCode: true)
        let light = LitSelection.Surface.glassRow.light(in: .dark)
        checkInk(.dark, on: row + (1 - row) * (light.top + light.bottom) / 2, selected: true)
    }

    func testDarkTextReadsOverPearlGlassOnBlack() {
        let glass = GlassPane(.light)
        let ground = Double(glass.ground.lift)
        checkInk(.light, on: ground, holdsCode: true)
        checkInk(.light, on: ground, selected: true, holdsCode: true)
        checkInk(.light, on: Double(glass.row.lift), selected: true)
    }

    func testTextReadsOverTheTide() {
        for scheme in [ColorScheme.light, .dark] {
            let fill = PaletteTide.fill(in: scheme).resolve(in: EnvironmentValues())
            checkInk(scheme, on: [fill.red, fill.green, fill.blue].map(Double.init))
        }
    }

    func testCodeReadsWithIncreasedContrast() {
        for (scheme, ground) in [(ColorScheme.dark, 0.06), (.light, 1)] {
            for selected in [false, true] {
                var environment = EnvironmentValues()
                environment.colorScheme = scheme
                environment.usesStrongInk = true
                environment.isOnPaneHighlight = selected
                let base = [ground, ground, ground]
                let page =
                    selected ? blend(PaneInk.selection.resolve(in: environment), over: base, in: environment) : base
                let card = blend(PaneInk.card.resolve(in: environment), over: page, in: environment)
                let style = MarkdownStyle(in: environment)
                for color in [style.dim, style.keyword, style.string, style.literal] {
                    let text = luminance(blend(Color(nsColor: color), over: card, in: environment))
                    let (light, dark) = (max(text, luminance(card)), min(text, luminance(card)))
                    XCTAssertGreaterThanOrEqual((light + 0.05) / (dark + 0.05), 4.5)
                }
            }
        }
    }

    private func blend(_ color: Color, over background: [Double], in environment: EnvironmentValues) -> [Double] {
        let color = color.resolve(in: environment)
        return zip([color.red, color.green, color.blue], background).map {
            Double($0) * Double(color.opacity) + $1 * (1 - Double(color.opacity))
        }
    }

    func testStrongInkIsNeverFainter() {
        var strong = EnvironmentValues()
        strong.usesStrongInk = true
        for ink in [PaneInk.dim, .placeholder, .onChip, .mark, .card, .chip, .action, .selection] {
            let plain = ink.resolve(in: EnvironmentValues()).resolve(in: EnvironmentValues()).opacity
            XCTAssertGreaterThan(ink.resolve(in: strong).resolve(in: strong).opacity, plain)
        }
    }

    private func checkInk(
        _ scheme: ColorScheme, on gray: Double, selected: Bool = false, holdsCode: Bool = false,
        file: StaticString = #filePath, line: UInt = #line
    ) {
        checkInk(scheme, on: [gray, gray, gray], selected: selected, holdsCode: holdsCode, file: file, line: line)
    }

    private func checkInk(
        _ scheme: ColorScheme, on ground: [Double], selected: Bool = false, holdsCode: Bool = false,
        file: StaticString = #filePath, line: UInt = #line
    ) {
        var environment = EnvironmentValues()
        environment.colorScheme = scheme
        environment.isOnPaneHighlight = selected
        func blend(_ ink: (EnvironmentValues) -> Color, over background: [Double]) -> [Double] {
            self.blend(ink(environment), over: background, in: environment)
        }
        func check(_ ink: (EnvironmentValues) -> Color, on background: [Double], atLeast minimum: Double = 4.5) {
            let text = luminance(blend(ink, over: background))
            let surface = luminance(background)
            let ratio = scheme == .dark ? (text + 0.05) / (surface + 0.05) : (surface + 0.05) / (text + 0.05)
            XCTAssertGreaterThanOrEqual(ratio, minimum, file: file, line: line)
        }
        for ink in [PaneInk.text.resolve, PaneInk.dim.resolve, PaneInk.placeholder.resolve, PaneFailure().resolve] {
            check(ink, on: ground)
        }
        check(PaneInk.onChip.resolve, on: blend(PaneInk.chip.resolve, over: ground))
        if holdsCode {
            let card = blend(PaneInk.card.resolve, over: ground)
            check(PaneInk.dim.resolve, on: card)
            for color in [\MarkdownStyle.keyword, \.string, \.literal] {
                check({ Color(nsColor: MarkdownStyle(in: $0)[keyPath: color]) }, on: card)
            }
        }
        // WCAG asks 3:1 of icons, not the 4.5:1 it asks of text.
        check(PaneInk.text.resolve, on: blend(PaneInk.action.resolve, over: ground), atLeast: 3)
    }

    private func luminance(_ color: [Double]) -> Double {
        let linear = color.map { $0 <= 0.04045 ? $0 / 12.92 : pow(($0 + 0.055) / 1.055, 2.4) }
        return 0.2126 * linear[0] + 0.7152 * linear[1] + 0.0722 * linear[2]
    }
}
