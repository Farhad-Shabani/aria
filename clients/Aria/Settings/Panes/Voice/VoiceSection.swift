import SwiftUI

struct VoiceSection: View {
    private static let monogramSide: CGFloat = 28

    @ObservedObject var voices: VoiceProfiles
    @ObservedObject var setup: SetupStatus
    let download: ModelDownload
    let editor: SettingsEditor
    let downloaded: @MainActor () async -> Void
    @State private var removing: EnrolledSpeaker?

    var body: some View {
        Section {
            // Setup comes first: the toggle below depends on it.
            if let speakers = voices.speakers {
                profiles(speakers)
            }
            ownVoiceOnly
                // On a row, not the form: the form first shows a waiting
                // view, and a task there would not run again once it loads.
                .task { await voices.refresh() }
        } header: {
            Text("Speakers")
        } footer: {
            NoticeText(notice: voices.failure)
        }
        .sheet(isPresented: Binding(get: { voices.enrollment != nil }, set: { if !$0 { voices.cancel() } })) {
            if let enrollment = voices.enrollment {
                VoiceEnrollmentSheet(voices: voices, enrollment: enrollment)
            }
        }
        .confirmationDialog(
            "Remove \(removing?.name ?? "")’s Voice?",
            isPresented: Binding(get: { removing != nil }, set: { if !$0 { removing = nil } }),
            presenting: removing
        ) { speaker in
            Button("Remove", role: .destructive) {
                Task {
                    await voices.remove(speaker.name)
                    // Removing the last owner turns "only type my voice" off.
                    await editor.settings.sync()
                }
            }
        } message: { _ in
            Text("Aria won’t recognize this voice anymore.")
        }
    }

    @ViewBuilder
    private func profiles(_ speakers: [EnrolledSpeaker]) -> some View {
        if case .absent(let bytes) = setup.speakerModel {
            ModelDownloadRow(
                id: SetupStatus.speakerModelID,
                title: "Speaker recognition",
                detail: Self.speakerModelDetail(bytes),
                download: download,
                downloaded: downloaded
            )
        } else if speakers.isEmpty {
            LabeledContent {
                Button("Set Up…") { voices.beginAdding() }
                    .buttonStyle(.borderedProminent)
            } label: {
                Text("Your Voice")
                Text("Teach Aria to tell you apart from others.")
            }
        } else {
            ForEach(speakers, id: \.name) { speaker in
                row(speaker)
            }
            HStack {
                Spacer()
                Button("Add Voice…") { voices.beginAdding() }
            }
        }
    }

    private static func speakerModelDetail(_ bytes: UInt64) -> String {
        "Labels speakers in Mac Audio and lets Aria recognize your voice. \(SetupState.size(bytes))."
    }

    private func row(_ speaker: EnrolledSpeaker) -> some View {
        LabeledContent {
            Menu {
                if speaker.role != .owner {
                    Button("Make Owner") { Task { await voices.makeOwner(speaker.name) } }
                }
                Button("Set Up Again…") { voices.beginRerecording(speaker) }
                Button("Remove…", role: .destructive) { removing = speaker }
            } label: {
                Image(systemName: "ellipsis.circle")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .accessibilityLabel("\(speaker.name) options")
        } label: {
            Label {
                Text(speaker.name)
                Text(speaker.role == .owner ? "Owner" : "Guest")
            } icon: {
                Text(speaker.name.prefix(1).uppercased())
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.white)
                    .frame(width: Self.monogramSide, height: Self.monogramSide)
                    .background(Circle().fill(.gray))
                    .accessibilityHidden(true)
            }
        }
    }

    /// Stays switchable off when the owner's voice is gone, so a stale
    /// setting can still be cleared.
    private var ownVoiceOnly: some View {
        Toggle(isOn: editor.binding(\.ownVoiceOnly, \.ownVoiceOnly)) {
            Text(SettingsRow.onlyTypeMyVoice.title)
            if let summary = voices.ownVoiceSummary {
                Text(summary)
            }
        }
        .disabled(!voices.hasOwner && !editor.snapshot.ownVoiceOnly)
        .settingsRow(.onlyTypeMyVoice)
    }
}
