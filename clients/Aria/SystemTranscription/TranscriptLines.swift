import SwiftUI

struct TranscriptLines: View {
    @ObservedObject var reader: TranscriptReader
    let transcript: SessionTranscript
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        LazyVStack(alignment: .leading, spacing: 0) {
            ForEach(Array(transcript.lines.enumerated()), id: \.element.id) { index, line in
                let startsSpeaker = transcript.startsSpeaker(at: index)
                let speaker = transcript.speaker(line.speakerID)
                TranscriptLineRow(seconds: line.seconds, isSelected: false) {
                    if startsSpeaker, let speaker {
                        SpeakerName(reader: reader, speaker: speaker, line: line)
                    }
                } words: {
                    Text(line.text)
                        .textSelection(.enabled)
                        .accessibilityLabel(SystemTranscript.spoken(line.text, by: speaker?.name, at: line.seconds))
                }
                .padding(.top, startsSpeaker && index > 0 ? style.speakerGap : 0)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct SpeakerName: View {
    private static let fieldWidth: CGFloat = 180

    @ObservedObject var reader: TranscriptReader
    let speaker: SessionTranscript.Speaker
    let line: SessionTranscript.Line
    @FocusState private var isFocused: Bool
    @State private var isHovered = false

    var body: some View {
        if reader.naming?.speaker == speaker.id, reader.naming?.line == line.id {
            TextField(speaker.heardLabel, text: name)
                .textFieldStyle(.plain)
                .focused($isFocused)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(PaneInk.chip, in: RoundedRectangle(cornerRadius: 5))
                .frame(width: Self.fieldWidth)
                .padding(.leading, -6)
                .onAppear { isFocused = true }
                .onSubmit(reader.submitName)
                .onExitCommand { reader.cancelNaming() }
                .onChange(of: isFocused) { _, isFocused in if !isFocused { reader.submitName() } }
                .accessibilityLabel("Speaker name")
        } else if reader.transcript?.isFileChanged == true {
            Text(speaker.name).accessibilityHidden(true)
        } else {
            Button(speaker.name) { reader.startNaming(speaker, on: line) }
                .buttonStyle(.plain)
                .underline(isHovered)
                .onHover { isHovered = $0 }
                .pointerStyle(.link)
                .help("Name This Speaker")
                .accessibilityHint("Changes the name in the whole transcript.")
        }
    }

    private var name: Binding<String> {
        Binding(get: { reader.naming?.name ?? "" }, set: { reader.naming?.name = $0 })
    }
}
