import SwiftUI

struct PaletteLiveRow: View {
    private static let recordSide: CGFloat = 22
    /// The glyph sits inside its frame, so the button reaches past the row's
    /// padding to end where other rows' trailing text does.
    private static let recordGlyphInset: CGFloat = 3

    @ObservedObject var systemTranscription: SystemTranscriptionStatus
    let isSelected: Bool
    let show: () -> Void
    let stop: () -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.colorScheme) private var scheme
    @State private var isHoveringRecord = false

    var body: some View {
        PaletteRow(
            symbol: "waveform", isSelected: isSelected, isSymbolAnimating: systemTranscription.isHearing, action: show
        ) {
            HStack(spacing: 10) {
                heard
                SystemTranscriptionClock(systemTranscription).paletteRowDetail()
            }
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("Live Transcript")
            .accessibilityValue(systemTranscription.flow?.heldLabel ?? "")
            .accessibilityHint("Shows the transcript.")
        } accessory: {
            recordButton.padding(.trailing, -Self.recordGlyphInset)
        }
    }

    private var heard: some View {
        let line = systemTranscription.transcript.lines.last
        return ZStack(alignment: .leading) {
            Text(line?.text ?? "Live Transcript")
                .paletteRowText(truncation: .head)
                .id(line?.id)
                .transition(reduceMotion ? .identity : .push(from: .bottom))
        }
        .clipped()
        .animation(reduceMotion ? nil : .smooth, value: line?.id)
    }

    @ViewBuilder
    private var recordButton: some View {
        if systemTranscription.isFinishing {
            ProgressView().controlSize(.small).frame(width: Self.recordSide, height: Self.recordSide)
                .accessibilityLabel("Finishing")
        } else {
            let isHearing = systemTranscription.isHearing
            Button(action: stop) {
                Image(systemName: isHoveringRecord ? "stop.circle.fill" : "record.circle")
                    .font(.title3)
                    // The system's red is too pale to stand out on light glass.
                    .foregroundStyle(
                        !isHearing ? .secondary : scheme == .light ? Color(red: 0.78, green: 0, blue: 0.08) : .red
                    )
                    .symbolEffect(
                        .pulse, options: .repeating, isActive: isHearing && !reduceMotion && !isHoveringRecord
                    )
                    .frame(width: Self.recordSide, height: Self.recordSide)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .onHover { isHoveringRecord = $0 }
            .help("Stop Transcribing (⌘.)")
            .accessibilityLabel("Stop Transcribing")
        }
    }
}
