import SwiftUI

/// The lines of a system transcription, following the newest one while the
/// reader stays at the end. The newest line rests above the bottom edge, so
/// the reader's eyes stay off the edge of the page.
struct SystemTranscriptView: View {
    private enum Metrics {
        /// Larger than body, to read at a glance while something else has the eyes.
        static let text = Font.title3
        static let lineSpacing: CGFloat = 4
        /// Above a new speaker's line. Each line's highlight inset already parts it from the next.
        static let speakerGap: CGFloat = 12
        static let stampWidth: CGFloat = 52
        static let stampSpacing: CGFloat = 12
    }

    /// How near the end still counts as at the end.
    private static let endSlack: CGFloat = 8
    /// How much of the visible height stays empty below the newest line.
    private static let roomBelow: CGFloat = 0.4
    private static let endID = "end"

    let transcript: SystemTranscript
    let isRunning: Bool
    let marked: Set<SystemTranscript.Line.ID>
    /// The marked line to keep in view.
    let focus: SystemTranscript.Line.ID?
    let select: (_ line: SystemTranscript.Line.ID, _ extending: Bool) -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var isPinnedToEnd = true
    @State private var isReaderScrolling = false
    @State private var visibleHeight: CGFloat = 0

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(transcript.lines) { line in
                        let startsSpeaker = transcript.startsSpeaker(line)
                        let isFirst = line.id == transcript.lines.first?.id
                        row(line, startsSpeaker: startsSpeaker, isSelected: marked.contains(line.id))
                            .padding(.top, startsSpeaker && !isFirst ? Metrics.speakerGap : 0)
                            .id(line.id)
                    }
                    Color.clear
                        .frame(height: visibleHeight * Self.roomBelow)
                        .id(Self.endID)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, PageLayout.textInset - PaletteBlockHighlight.inset)
                .padding(.vertical, PageLayout.verticalInset - PaletteBlockHighlight.inset)
            }
            .overlay {
                if transcript.lines.isEmpty {
                    ContentUnavailableView(
                        isRunning ? "Transcribing Your Mac’s Audio…" : "Nothing Transcribed", systemImage: "waveform")
                }
            }
            // Only the reader's own scrolling moves the pin. The scroll view also shifts as it
            // measures lines, and that shift would leave the newest line behind.
            .onScrollPhaseChange { _, phase in
                isReaderScrolling = [.tracking, .interacting, .decelerating].contains(phase)
            }
            .onScrollGeometryChange(for: Bool.self) { geometry in
                geometry.visibleRect.maxY >= geometry.contentSize.height - Self.endSlack
            } action: { _, isAtEnd in
                if isReaderScrolling { isPinnedToEnd = isAtEnd }
            }
            .onScrollGeometryChange(for: CGFloat.self) { geometry in
                geometry.containerSize.height - geometry.contentInsets.top - geometry.contentInsets.bottom
            } action: { _, height in
                visibleHeight = height
            }
            // Following the newest line would flash the scroller with every line.
            .scrollIndicators(isFollowing ? .hidden : .automatic)
            .onAppear { scrollToEnd(proxy) }
            .onChange(of: focus) { _, focus in
                if let focus {
                    withAnimation(reduceMotion ? nil : .paletteQuick) { proxy.scrollTo(focus) }
                } else if isFollowing {
                    scrollToEnd(proxy)
                }
            }
            // The last line also grows as words join it.
            .onChange(of: transcript.lines.last) {
                if isFollowing { scrollToEnd(proxy) }
            }
        }
    }

    /// A marked line holds the page still. Marking leaves the pin alone, so the page follows
    /// again once nothing is marked.
    private var isFollowing: Bool { isPinnedToEnd && focus == nil }

    private func row(_ line: SystemTranscript.Line, startsSpeaker: Bool, isSelected: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: Metrics.stampSpacing) {
            Text(SystemTranscript.shortStamp(line.offsetSeconds))
                .font(.callout.monospacedDigit())
                .foregroundStyle(.tertiary)
                .frame(width: Metrics.stampWidth, alignment: .leading)
            VStack(alignment: .leading, spacing: 2) {
                if startsSpeaker {
                    // Lighter while the label is a guess.
                    Text(line.speakerLabel)
                        .font(.callout.weight(.semibold))
                        .foregroundStyle(line.hasTentativeSpeaker ? .tertiary : .secondary)
                }
                Text(line.text)
                    .font(Metrics.text)
                    .lineSpacing(Metrics.lineSpacing)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .modifier(PaletteBlockHighlight(isFocused: isSelected))
        .contentShape(Rectangle())
        .onTapGesture { select(line.id, NSEvent.modifierFlags.contains(.shift)) }
        // VoiceOver names the speaker on every line, since it can't see the one above.
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(
            line.speakerLabel.isEmpty
                ? "\(SystemTranscript.shortStamp(line.offsetSeconds)), \(line.text)"
                : "\(SystemTranscript.shortStamp(line.offsetSeconds)), \(line.speakerLabel): \(line.text)"
        )
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityAction { select(line.id, false) }
    }

    private func scrollToEnd(_ proxy: ScrollViewProxy) {
        guard !transcript.lines.isEmpty else { return }
        proxy.scrollTo(Self.endID, anchor: .bottom)
    }
}
