import SwiftUI

struct TranscriptionFailureNote: View {
    let failure: SystemTranscriptionStatus.Failure
    let dismiss: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            NoticeText(notice: failure.message)
            if failure.opensSystemSettings {
                Button("Open System Settings", action: SetupClient.openSystemAudioSettings)
                    .buttonStyle(.link)
                    .fixedSize()
            }
            DismissButton(title: "Dismiss transcription error", dismiss: dismiss)
        }
    }
}
