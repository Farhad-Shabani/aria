import SwiftUI

/// One unsaved transcript, to save where the person chooses, or discard.
struct PaletteUnsavedPage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var unsaved: UnsavedTranscripts
    @ObservedObject var systemTranscription: SystemTranscriptionStatus
    let transcript: UnsavedTranscript
    @State private var text: UnsavedTranscriptText?

    var body: some View {
        PaletteBars {
            PaletteHeader(back: controller.escape) {
                Text(UnsavedTranscripts.title)
            } detail: {
                Text(detail)
            }
        } content: {
            content
        } bottom: {
            PaletteFooter {
                if let error = unsaved.error(on: transcript) {
                    NoticeText(notice: error)
                } else if let failure = systemTranscription.failure, isLastSession {
                    TranscriptionFailureNote(failure: failure, dismiss: systemTranscription.dismissFailures)
                } else if unsaved.isHistoryFull && controller.model.keepsHistory {
                    Text(UnsavedTranscripts.historyFullNotice)
                }
            } actions: {
                PaletteFooterActions(
                    actions: controller.actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
            }
        }
        .task(id: transcript) {
            // History may have made room since the list was read.
            await unsaved.refresh()
            if let read = await unsaved.text(of: transcript) { text = read }
        }
        .confirmationDialog(
            "Discard This Transcript?",
            isPresented: Binding(
                get: { controller.model.transcriptConfirmation != nil },
                set: { if !$0 { controller.model.transcriptConfirmation = nil } }),
            titleVisibility: .visible, presenting: controller.model.transcriptConfirmation
        ) { destination in
            Button("Save…") { controller.saveShownTranscript(returningTo: destination) }
            Button("Discard", role: .destructive) { controller.finishTranscript(.discard, returningTo: destination) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Its transcript file and any saved audio will be deleted. This can’t be undone.")
        }
        .confirmationDialog(
            "Aria Is Still Improving This Transcript",
            isPresented: Binding(
                get: { controller.model.earlySave != nil }, set: { if !$0 { controller.model.earlySave = nil } }),
            titleVisibility: .visible, presenting: controller.model.earlySave
        ) { destination in
            Button("Save When Ready") { controller.chooseFile(whenReady: true, returningTo: destination) }
                .keyboardShortcut(.defaultAction)
            Button("Save Now") { controller.chooseFile(returningTo: destination) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Choose the place now. If you quit Aria before it’s ready, the transcript stays in the search bar.")
        }
    }

    private var isLastSession: Bool {
        systemTranscription.transcriptFile?.standardizedFileURL == transcript.path.standardizedFileURL
    }

    private var detail: String {
        let started = transcript.startedAt.formatted(date: .abbreviated, time: .shortened)
        return "\(started) · \(Duration.seconds(transcript.duration.rounded()).lengthLabel)"
    }

    @ViewBuilder
    private var content: some View {
        switch text {
        case nil:
            PalettePageProgress("Loading…")
        case .unreadable:
            ContentUnavailableView(
                "Can’t Read Transcript", systemImage: "doc.questionmark",
                description: Text("Aria can’t read this transcript file. You can still save or discard it."))
        case .unavailable:
            ContentUnavailableView(
                "Aria Isn’t Running", systemImage: "power",
                description: Text(DaemonFailure.offlineMessage))
        case .whole(let words), .truncated(let words):
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    if case .truncated = text {
                        Text(PaletteEntryDetail.cutShortNote(file: transcript.path)).foregroundStyle(PaneInk.dim)
                    }
                    Text(words).textSelection(.enabled)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, PageLayout.textInset)
                .padding(.vertical, PageLayout.verticalInset)
                .paletteScrollBar()
            }
        }
    }
}

struct PaletteUnsavedRow: View {
    let title: String
    let detail: String
    var isFinishing = false
    let isSelected: Bool
    let action: () -> Void

    var body: some View {
        PaletteRow(symbol: HistorySection.systemTranscription.symbol, isSelected: isSelected, action: action) {
            Text(title)
                .paletteRowText()
        } accessory: {
            // The detail sits outside the row's button, so it needs its own tap gesture.
            HStack(spacing: 6) {
                if isFinishing { ProgressView().controlSize(.mini).accessibilityHidden(true) }
                Text(detail).paletteRowDetail()
            }
            .contentShape(Rectangle())
            .onTapGesture(perform: action)
        }
    }
}
