import SwiftUI

struct UnlabeledSpeakersNote: View {
    enum Fix: Equatable {
        case download
        /// A session checks for the model once, as it starts.
        case nextTranscription
        case settingsFile
    }

    let fix: Fix
    let showSettings: () -> Void
    let openSettingsFile: () -> Void
    @Environment(\.transcriptStyle) private var style

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack(spacing: 8) {
                label
                Spacer(minLength: 8)
                solution
            }
            VStack(alignment: .leading, spacing: 4) {
                label
                solution
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
        .font(.caption)
        .padding(.horizontal, style.inset)
        .padding(.top, PageLayout.verticalInset)
        .padding(.bottom, PaneBlockHighlight.inset)
    }

    private var label: some View {
        Label(SystemTranscriptionStatus.unlabeledNote, systemImage: "person.2.slash")
            .foregroundStyle(PaneInk.dim)
            .fixedSize()
    }

    @ViewBuilder
    private var solution: some View {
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
}
