import SwiftUI

/// The chat has its own page.
struct TranscriptTabContent: View {
    let tabs: TranscriptTabs
    @ObservedObject var reader: TranscriptReader
    /// Shows when the reader has no lines to show over it.
    let text: String
    let note: TranscriptNote?
    let copyCode: (String) -> Void
    let actions: NoteActions
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        ScrollView {
            content
                .padding(.horizontal, style.inset)
                .paletteScrollBar()
        }
        .contentMargins(
            .vertical, PaneBlockHighlight.verticalMargin + PaneBlockHighlight.inset, for: .scrollContent
        )
        // Without a new identity, the next tab inherits the scroll position.
        .id(tabs.current)
    }

    @ViewBuilder
    private var content: some View {
        switch tabs.current {
        case .note: if let note { NoteProgress(state: note.state, actions: actions) }
        case .result: if let result = tabs.result { MarkdownText(source: result.text, copyCode: copyCode) }
        case .transcript, .chat:
            VStack(alignment: .leading, spacing: 14) {
                if let caveat = reader.caveat { Text(caveat).font(style.stamp).foregroundStyle(PaneInk.dim) }
                if let transcript = reader.lines(over: text) {
                    TranscriptLines(reader: reader, transcript: transcript)
                        // Each line already has the inset of its highlight.
                        .padding(-PaneBlockHighlight.inset)
                } else {
                    Text(text)
                        .font(style.text)
                        .lineSpacing(style.lineSpacing)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
        }
    }
}

struct NoteActions {
    let retry: () -> Void
    /// `nil` where another Stop is on screen.
    var cancel: (() -> Void)?
}

private struct NoteProgress: View {
    let state: TranscriptNote.State
    let actions: NoteActions

    var body: some View {
        switch state {
        case .writing:
            HStack(spacing: 8) {
                ProgressView().controlSize(.small)
                Text("Writing…").foregroundStyle(PaneInk.dim)
                if let cancel = actions.cancel {
                    Button("Stop", action: cancel).buttonStyle(PaneChoiceStyle())
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        case .failed(let failure):
            VStack(alignment: .leading, spacing: 10) {
                Text(failure.message)
                if failure.canRetry {
                    Button("Try Again", action: actions.retry).buttonStyle(PaneChoiceStyle(isProminent: true))
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}
