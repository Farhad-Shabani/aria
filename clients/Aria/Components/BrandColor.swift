import SwiftUI

/// Aria's brand colors: a spice over system colors, never the default.
struct BrandColor: ShapeStyle, Equatable, Sendable {
    private let red: Double
    private let green: Double
    private let blue: Double

    /// Text and actions on dark.
    static let ink = BrandColor(hex: 0xECEBE7)
    /// The ground under ink, and text on light.
    static let paper = BrandColor(hex: 0x111214)
    /// Something alive: the current step, words arriving, a phone paired.
    static let glow = BrandColor(hex: 0x96F0D7)
    /// The sea's night, top and bottom.
    static let deep = BrandColor(hex: 0x0E0E0F)
    /// The sea's night at the horizon.
    static let haze = BrandColor(hex: 0x18181A)
    /// Water far off and in the troughs.
    static let slate = BrandColor(hex: 0x3E3E42)
    /// Water lit on the crests.
    static let silver = BrandColor(hex: 0xECEEF2)
    /// Dividers and field edges, as the logo's hairlines.
    static let hairline = ink.color.opacity(0.1)

    static func text(in scheme: ColorScheme) -> BrandColor { scheme == .light ? paper : ink }

    var color: Color { Color(red: red, green: green, blue: blue) }

    func resolve(in environment: EnvironmentValues) -> Color { color }

    func mixed(with other: BrandColor, by share: Double) -> BrandColor {
        BrandColor(
            red: red + (other.red - red) * share,
            green: green + (other.green - green) * share,
            blue: blue + (other.blue - blue) * share)
    }
}

extension BrandColor {
    private init(hex: UInt32) {
        self.init(
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255)
    }
}
