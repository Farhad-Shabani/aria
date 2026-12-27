import SwiftUI

/// What the microphone does, on the open page of a call.
struct CallMicrophone: Equatable {
    let words: String
    let symbol: String

    /// `nil` when there is nothing to say, as while nothing is recorded.
    init?(_ flow: SessionFlow) {
        guard !flow.isHeld, let microphone = flow.microphone else { return nil }
        switch microphone {
        case .on where flow.isInCall:
            words = "on, even if you mute yourself"
            symbol = "mic.fill"
        case .on:
            words = "on"
            symbol = "mic.fill"
        case .waiting:
            words = "waits for the call"
            symbol = "mic"
        case .failing:
            words = "can’t hear you"
            symbol = "mic.slash"
        case .off:
            words = "off"
            symbol = "mic.slash"
        }
    }
}

struct CallMicrophoneLabel: View {
    let microphone: CallMicrophone

    var body: some View {
        HStack(spacing: 4) {
            Image(systemName: microphone.symbol)
            Text(microphone.words).lineLimit(1)
        }
        .help("Your microphone: \(microphone.words)")
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Your microphone: \(microphone.words)")
    }
}
