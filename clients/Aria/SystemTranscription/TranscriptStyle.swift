import SwiftUI

struct TranscriptStyle: Equatable {
    let text: Font
    let speaker: Font
    let stamp: Font
    let lineSpacing: CGFloat
    /// Added above a new speaker's line, on top of each line's highlight inset.
    let speakerGap: CGFloat
    let stampWidth: CGFloat
    let stampSpacing: CGFloat
    let inset: CGFloat

    static let page = TranscriptStyle(
        // Larger than body, to read at a glance while something else has the eyes.
        text: .title3, speaker: .callout.weight(.semibold), stamp: .callout,
        lineSpacing: 4, speakerGap: 12, stampWidth: 52, stampSpacing: 12, inset: PageLayout.textInset)
}

extension EnvironmentValues {
    @Entry var transcriptStyle = TranscriptStyle.page
}
