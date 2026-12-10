import SwiftUI

struct VoicePage: View {
    @ObservedObject var state: SetupState
    @FocusState private var isNameFocused: Bool

    var body: some View {
        CardRow {
            VStack(alignment: .leading, spacing: SetupMetrics.fieldNoteGap) {
                TextField("Name", text: $state.voiceName, prompt: Text("Your name"))
                    .focused($isNameFocused)
                    .setupField(isFocused: isNameFocused)
                    .disabled(state.isBusy)
                    .onAppear { isNameFocused = true }
                Group {
                    if state.voiceSampling == nil {
                        Text(
                            "You’ll read \(VoiceProfiles.samples) short sentences aloud. macOS may ask for the microphone."
                        )
                    }
                    NoticeText(notice: state.notice)
                }
                .setupNote()
            }
        }
        if let sampling = state.voiceSampling {
            CardRow {
                SentenceReading(sampling: sampling).frame(maxWidth: .infinity)
            }
        }
    }
}
