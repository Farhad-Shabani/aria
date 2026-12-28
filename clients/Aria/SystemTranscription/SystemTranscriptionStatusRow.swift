import SwiftUI

struct SystemTranscriptionStatusRow: View {
    @ObservedObject var status: SystemTranscriptionStatus
    let transcribe: (CallAlert) -> Void

    var body: some View {
        if status.isRunning {
            let question = status.flow?.question
            HStack(spacing: 8) {
                Image(systemName: status.symbol).foregroundStyle(.secondary).accessibilityHidden(true)
                Text(question?.callTitle ?? status.title)
                Spacer(minLength: 8)
                if status.isFinishing {
                    ProgressView().controlSize(.small)
                } else if let question {
                    answers(to: question)
                } else {
                    Button("Stop") { Task { await status.stop() } }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .fixedSize()
                        .accessibilityLabel("Stop Transcribing")
                }
            }
            .padding(.horizontal, 8)
        } else {
            if let failure = status.failure {
                VStack(alignment: .leading, spacing: 4) {
                    MenuFailure(
                        message: failure.message, dismissTitle: "Dismiss transcription error",
                        dismiss: status.dismissFailures)
                    if failure.opensSystemSettings {
                        Button("Open System Settings", action: SetupClient.openSystemAudioSettings)
                    }
                }
            }
            if let alert = status.callAlert {
                Button {
                    transcribe(alert)
                } label: {
                    Text(alert.transcribeTitle).frame(maxWidth: .infinity, alignment: .leading)
                }
                .disabled(status.isStarting)
            }
        }
    }

    private func answers(to question: SessionQuestion) -> some View {
        let answers = question.callAnswers
        func answer(_ answer: SessionAnswer) { Task { await status.answer(question.id, answer) } }
        return Menu(answers.first.title) {
            ForEach(answers.others) { choice in
                Button(choice.title) { answer(choice.answer) }
            }
        } primaryAction: {
            answer(answers.first.answer)
        }
        .menuStyle(.button)
        .buttonStyle(.bordered)
        .controlSize(.small)
        .fixedSize()
        .disabled(status.requests.contains(.answer(question.id)))
    }
}
