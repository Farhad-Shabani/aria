import AppKit
import SwiftUI

struct MarkdownStyle: Equatable {
    let text: NSColor
    let dim: NSColor
    let chip: NSColor
    let card: NSColor
    let hairline: NSColor
    let quoteBar: NSColor
    let keyword: NSColor
    let string: NSColor
    let literal: NSColor

    let body = NSFont.preferredFont(forTextStyle: .body)
    let caption = NSFont.preferredFont(forTextStyle: .caption1)
    let code: NSFont

    init(in environment: EnvironmentValues) {
        func ink(_ ink: PaneInk) -> NSColor { NSColor(ink.resolve(in: environment)) }
        let text = ink(.text)
        // Each hue needs a different share of text color for contrast on glass.
        func tinted(_ color: Color, light: Double, dark: Double) -> NSColor {
            if environment.needsStrongInk { return text }
            let onDark = environment.isOnPaneHighlight ? 0.92 : dark
            let share = environment.colorScheme == .light ? light : onDark
            let hue = NSColor(Color(color.resolve(in: environment)))
            return hue.blended(withFraction: share, of: text) ?? text
        }
        self.text = text
        dim = ink(.dim)
        chip = ink(.chip)
        card = ink(.card)
        hairline = chip
        quoteBar = ink(.mark)
        keyword = tinted(.purple, light: 0.5, dark: 0.73)
        string = tinted(.orange, light: 0.7, dark: 0.45)
        literal = tinted(.blue, light: 0.55, dark: 0.64)
        code = .monospacedSystemFont(ofSize: body.pointSize - 1, weight: .regular)
    }

    func heading(_ level: Int) -> NSFont {
        switch level {
        case 1: NSFont.preferredFont(forTextStyle: .title2).adding(.bold)
        case 2: NSFont.preferredFont(forTextStyle: .title3).adding(.bold)
        default: .preferredFont(forTextStyle: .headline)
        }
    }
}

extension NSFont {
    func adding(_ traits: NSFontDescriptor.SymbolicTraits) -> NSFont {
        let descriptor = fontDescriptor.withSymbolicTraits(fontDescriptor.symbolicTraits.union(traits))
        return NSFont(descriptor: descriptor, size: pointSize) ?? self
    }
}
