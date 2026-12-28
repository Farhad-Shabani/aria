import SwiftUI

struct TranscriptLineRow<Speaker: View, Words: View>: View {
    let seconds: UInt64
    let isSelected: Bool
    @ViewBuilder let speaker: Speaker
    @ViewBuilder let words: Words
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: style.stampSpacing) {
            Text(SystemTranscript.shortStamp(seconds))
                .font(style.stamp.monospacedDigit())
                .foregroundStyle(PaneInk.dim)
                .fixedSize()
                .frame(minWidth: style.stampWidth, alignment: .leading)
                // The words' label says the time too.
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 2) {
                speaker
                    .font(style.speaker)
                    .foregroundStyle(PaneInk.dim)
                words
                    .font(style.text)
                    .lineSpacing(style.lineSpacing)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .modifier(PaneBlockHighlight(isFocused: isSelected))
        .contentShape(Rectangle())
    }
}
