import SwiftUI

/// How the overlays look, and where they sit at the bottom of the screen.
enum OverlayStyle {
    static let fill = BrandColor.deep.color.opacity(0.75)
    static let ink = BrandColor.ink.color
    static let dimInk = BrandColor.ink.color.opacity(0.5)
    static let cardCornerRadius: CGFloat = 12
    static let labelFont = Font.system(size: 12, weight: .medium)
    static let captionFont = Font.system(size: 13, weight: .medium)
    static let glyphFont = Font.system(size: 10, weight: .bold)
    static let outlineGlyphFont = Font.caption.weight(.medium)
    /// The waves while a voice's words are typed: brighter than recording's
    /// red, with a halo.
    static let typedVoiceTint = Color(red: 1.0, green: 0.50, blue: 0.54)
    static let typedVoiceHalo = typedVoiceTint.opacity(0.8)
    static let typedVoiceHaloRadius: CGFloat = 3.5
    /// Faint, not gone, while a voice is kept out, so the pill still reads
    /// as listening.
    static let keptOutVoiceOpacity = 0.3
    /// A step below a typed voice, so the change to typed stands out.
    static let unjudgedVoiceOpacity = 0.85
    /// Faint while the microphone is too quiet to hear, as a kept-out voice
    /// is: either way, the words aren't getting through.
    static let tooQuietVoiceOpacity = 0.3
    /// How the faint wave and the word "too quiet" come and go, together.
    static let tooQuietFade = Animation.easeInOut(duration: 0.3)

    /// Frosted glass, dark enough that white text and a colored glow read
    /// over any window.
    static let frost = BrandColor.deep.color.opacity(0.85)
    /// How much of the blur shows. AppKit fixes the radius, so a lighter blur
    /// mixes in the sharp windows behind.
    static let frostBlur = 0.5
    /// Aria answering a chat counts as alive, so it glows mint.
    static let chatGlow = BrandColor.glow.color
    /// How opaque that glow is at rest. Faint, since mint is bright.
    static let chatGlowOpacity = 0.3
    /// A faint top light and lit edge, so the pane looks slightly raised.
    static let frostSheen = BrandColor.ink.color.opacity(0.05)
    static let frostEdge = LinearGradient(
        colors: [BrandColor.ink.color.opacity(0.2), BrandColor.ink.color.opacity(0.06)],
        startPoint: .top,
        endPoint: .bottom
    )
    static let frostEdgeWidth: CGFloat = 0.75
    /// Cool, so the rim reads apart from the neutral edge. As bright as the
    /// status tints.
    static let vocabularyTint = Color(red: 0.56, green: 0.70, blue: 0.90)
    /// A step brighter once ready, so the finished line reads as settled.
    static let vocabularyLoadingOpacity = 0.6
    static let vocabularyReadyOpacity = 1.0
    static let vocabularyRimWidth: CGFloat = 1.5
    static let vocabularyHalo = vocabularyTint.opacity(0.8)
    static let vocabularyHaloRadius: CGFloat = 2

    static let recordingTint = Color(red: 0.88, green: 0.42, blue: 0.45)
    static let workingTint = Color(red: 0.90, green: 0.75, blue: 0.48)
    static let doneTint = BrandColor.glow.color
    static let quietTint = Color(white: 0.72)

    /// Room for the longest failure message; the capsule centres in it.
    static let pillWidth: CGFloat = 480
    static let pillBottomMargin: CGFloat = 40 - GlassStyle.shadowBelow
    static let captionWidth: CGFloat = 720
    /// High enough to clear the status pill, so both can show at once.
    static let captionBottomMargin: CGFloat = 96
}
