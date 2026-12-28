import SwiftUI

/// The lines of a system transcription, following the newest one while the
/// reader stays at the end. The newest line rests above the bottom edge, so
/// the reader's eyes stay off the edge of the page.
struct SystemTranscriptView: View {
    /// How near the end still counts as at the end.
    private static let endSlack: CGFloat = 8
    /// How much of the visible height stays empty below the newest line.
    private static let roomBelow: CGFloat = 0.4
    private static let endID = "end"

    let transcript: SystemTranscript
    let placeholder: String
    let marked: Set<SystemTranscript.Line.ID>
    /// The marked line to keep in view.
    let focus: SystemTranscript.Line.ID?
    let select: (_ line: SystemTranscript.Line.ID, _ extending: Bool) -> Void
    @Environment(\.transcriptStyle) private var style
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
                            .padding(.top, startsSpeaker && !isFirst ? style.speakerGap : 0)
                            .id(line.id)
                    }
                    Color.clear
                        .frame(height: visibleHeight * Self.roomBelow)
                        .id(Self.endID)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, PageLayout.textInset - PaneBlockHighlight.inset)
                .paletteScrollBar()
            }
            .contentMargins(.vertical, PaneBlockHighlight.verticalMargin, for: .scrollContent)
            .overlay {
                if transcript.lines.isEmpty {
                    ContentUnavailableView(placeholder, systemImage: "waveform")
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
        TranscriptLineRow(seconds: line.offsetSeconds, isSelected: isSelected) {
            if startsSpeaker { Text(line.speakerLabel) }
        } words: {
            Text(line.text)
        }
        .onTapGesture { select(line.id, NSEvent.modifierFlags.contains(.shift)) }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(line.spoken)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityAction { select(line.id, false) }
    }

    private func scrollToEnd(_ proxy: ScrollViewProxy) {
        guard !transcript.lines.isEmpty else { return }
        proxy.scrollTo(Self.endID, anchor: .bottom)
    }
}

extension SystemTranscript.Line {
    var speaker: String? { speakerLabel.isEmpty ? nil : speakerLabel }
    var spoken: String { SystemTranscript.spoken(text, by: speaker, at: offsetSeconds) }
}
