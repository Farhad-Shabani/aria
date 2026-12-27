import SwiftUI

struct PaletteEntryDetail: View {
    /// One scroll target per block, so the keys bring the current one into view.
    private enum Block: Hashable {
        case entry
        case result(UInt64)
    }

    let entry: HistoryItem
    /// Oldest first.
    let thread: [PromptResult]
    /// The result the keys rest on. `nil` rests on the entry. Nothing is marked while there is no
    /// thread to move through.
    let focus: PromptResult.ID?
    let copy: (String) -> Void
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private var focusedBlock: Block? {
        guard !thread.isEmpty else { return nil }
        return focus.map(Block.result) ?? .entry
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    explanation
                    if let warning = entry.warning {
                        Text(warning).foregroundStyle(PaneInk.dim)
                    }
                    content
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .modifier(PaletteBlockHighlight(isFocused: focusedBlock == .entry))
                        .id(Block.entry)
                    ForEach(thread) { result in
                        PromptResultView(result: result, copy: copy)
                            .modifier(PaletteBlockHighlight(isFocused: focusedBlock == .result(result.id)))
                            .id(Block.result(result.id))
                    }
                }
                .padding(.horizontal, PageLayout.textInset - PaletteBlockHighlight.inset)
                .paletteScrollBar()
            }
            .contentMargins(.vertical, PaletteBlockHighlight.verticalMargin, for: .scrollContent)
            // A thread arriving marks the entry without moving the reader.
            .onChange(of: focusedBlock) { old, block in
                guard old != nil, let block else { return }
                withAnimation(reduceMotion ? nil : .paletteQuick) { proxy.scrollTo(block) }
            }
        }
    }

    @ViewBuilder
    private var content: some View {
        switch entry.kind {
        case .dictation:
            Text(entry.text)
        case .systemTranscription(let transcript, let read):
            if let note = Self.note(transcript: transcript, read: read) {
                Text(note).foregroundStyle(PaneInk.dim)
            }
            Text(entry.text)
        case .ask(let reply):
            VStack(alignment: .leading, spacing: 12) {
                Text(entry.text).font(.headline)
                if let reply { MarkdownText(source: reply, copyCode: copy) }
            }
        }
    }

    private static func note(transcript: String, read: HistoryItem.TranscriptRead?) -> String? {
        return switch read {
        case .truncated: cutShortNote(file: URL(fileURLWithPath: transcript))
        case .unavailable: "The transcript file is gone or can’t be read, so this is only its start."
        case .whole, nil: nil
        }
    }

    static func cutShortNote(file: URL) -> String {
        "This is the first 1 MB. The whole transcript is in \(file.lastPathComponent)."
    }

    private var couldNotDeliver: String {
        if case .ask(reply: nil) = entry.kind { return entry.message ?? ChatAsk.failed }
        return "Aria couldn’t type the text. You can copy it below."
    }

    @ViewBuilder
    private var explanation: some View {
        switch entry.status {
        case .transcriptionFailed:
            Label("Couldn’t Transcribe", systemImage: "exclamationmark.triangle")
                .font(.headline)
            Text(entry.message ?? "Aria couldn’t finish transcribing this recording.")
                .foregroundStyle(PaneInk.dim)
            if let note = entry.audioNote {
                Text(note).foregroundStyle(PaneInk.dim)
            }
            if !entry.text.isEmpty {
                Text("Incomplete text").font(.caption).foregroundStyle(PaneInk.dim)
            }
        case .deliveryFailed:
            Text(couldNotDeliver)
                .foregroundStyle(PaneInk.dim)
        case .deletionPending:
            Text("Deletion is pending. Aria will finish removing this entry and its recording.")
                .foregroundStyle(PaneInk.dim)
        case .success, .recovered:
            EmptyView()
        }
    }
}
