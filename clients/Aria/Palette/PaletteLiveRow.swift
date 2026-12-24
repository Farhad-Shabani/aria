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
        PaletteRow(symbol: "waveform", isSelected: isSelected, isSymbolAnimating: true, action: show) {
            HStack(spacing: 10) {
                heard
                SystemTranscriptionClock(systemTranscription).paletteRowDetail()
            }
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("Live Transcript")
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

    /// Red while recording, as a recorder's is. Hovering turns it into a stop symbol.
    @ViewBuilder
    private var recordButton: some View {
        if systemTranscription.isStopping {
            ProgressView().controlSize(.small).frame(width: Self.recordSide, height: Self.recordSide)
                .accessibilityLabel("Stopping")
        } else {
            Button(action: stop) {
                Image(systemName: isHoveringRecord ? "stop.circle.fill" : "record.circle")
                    .font(.title3)
                    // The system's red is too pale to stand out on light glass.
                    .foregroundStyle(scheme == .light ? Color(red: 0.78, green: 0, blue: 0.08) : .red)
                    .symbolEffect(.pulse, options: .repeating, isActive: !reduceMotion && !isHoveringRecord)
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
