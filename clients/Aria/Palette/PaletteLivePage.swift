import SwiftUI

/// The transcript, as it streams in.
struct PaletteLivePage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var systemTranscription: SystemTranscriptionStatus
    @ObservedObject var setup: SetupStatus
    @ObservedObject var history: HistoryState

    var body: some View {
        PaletteBars {
            header
        } content: {
            VStack(spacing: 0) {
                if systemTranscription.isUnlabeled {
                    UnlabeledSpeakersNote(
                        fix: UnlabeledSpeakersNote.Fix(setup.speakerModel),
                        showSettings: { controller.showSettings(.pane(.recognition)) },
                        openSettingsFile: controller.openSettingsFile)
                }
                let marked = controller.model.lineSelection.marked(in: systemTranscription.transcript.lineIDs)
                SystemTranscriptView(
                    transcript: systemTranscription.transcript, placeholder: placeholder,
                    marked: Set(marked?.lines ?? []), focus: marked?.focus, select: controller.selectLine)
            }
        } bottom: {
            PaletteFooter {
                if systemTranscription.didFailToStop {
                    NoticeText(notice: SystemTranscriptionStatus.stopFailure)
                } else if let error = history.error {
                    NoticeText(notice: error.message)
                } else if let notice = history.notice {
                    Text(notice)
                } else if let failure = systemTranscription.failure {
                    HStack(spacing: 8) {
                        TranscriptionFailureNote(failure: failure, dismiss: systemTranscription.dismissFailures)
                        if let file = systemTranscription.transcriptFile {
                            TranscriptFileNote(file: file, isRunning: false)
                        }
                    }
                } else if let file = systemTranscription.transcriptFile {
                    TranscriptFileNote(file: file, isRunning: systemTranscription.isRunning)
                }
            } actions: {
                PaletteFooterActions(
                    actions: controller.actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
            }
        }
        .announcingNotes(of: history)
    }

    private var header: some View {
        PaletteHeader(back: controller.escape) {
            Text("Live Transcript")
        } detail: {
            SystemTranscriptionClock(systemTranscription)
        }
    }

    private var placeholder: String {
        systemTranscription.isRunning ? systemTranscription.emptyLabel : "Nothing Transcribed"
    }
}

private struct TranscriptFileNote: View {
    private static let showInFinder = "Show in Finder"

    let file: URL
    let isRunning: Bool
    @State private var isHovered = false

    var body: some View {
        HStack(spacing: 3) {
            Text(isRunning ? "Saving to" : "Saved to")
            Button {
                NSWorkspace.shared.activateFileViewerSelecting([file])
            } label: {
                Text(file.lastPathComponent).underline(isHovered)
            }
            .buttonStyle(.link)
            .truncationMode(.middle)
            .pointerStyle(.link)
            .onHover { isHovered = $0 }
            .help(Self.showInFinder)
            .accessibilityHint(Self.showInFinder)
        }
    }
}

struct UnlabeledSpeakersNote: View {
    enum Fix: Equatable {
        case download
        /// A session checks for the model once, as it starts.
        case nextTranscription
        case settingsFile

        init(_ speakerModel: SpeakerModelState) {
            switch speakerModel {
            // Unknown offers the download too: Settings shows the real state.
            case .absent, .unknown: self = .download
            case .onDisk: self = .nextTranscription
            case .external: self = .settingsFile
            }
        }
    }

    let fix: Fix
    let showSettings: () -> Void
    let openSettingsFile: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Label(SystemTranscriptionStatus.unlabeledNote, systemImage: "person.2.slash")
                .foregroundStyle(PaneInk.dim)
            Spacer(minLength: 8)
            switch fix {
            case .download:
                Button("Download Speaker Recognition…", action: showSettings)
                    .buttonStyle(.link)
            case .nextTranscription:
                Text("Your next transcription labels speakers.")
                    .foregroundStyle(PaneInk.dim)
            case .settingsFile:
                Button("Open Settings File", action: openSettingsFile)
                    .buttonStyle(.link)
                    .help("The settings file names a speaker recognition model that isn’t there.")
            }
        }
        .font(.caption)
        .padding(.horizontal, PageLayout.textInset)
        .padding(.top, PageLayout.verticalInset)
    }
}
