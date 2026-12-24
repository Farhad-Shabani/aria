import SwiftUI

struct PaletteInputButton: View {
    @ObservedObject var controller: PaletteController
    let button: PaletteActions.InputButton
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        ZStack {
            switch button {
            case .dictation:
                let phase = controller.dictation.phase
                Button(action: controller.toggleDictation) {
                    Label(phase.title, systemImage: phase.symbol)
                        .foregroundStyle(.secondary)
                        .paletteBarButton(on: .clear)
                }
                .disabled(!phase.canToggle)
                .help(phase.title)
                .transition(.opacity)
            case .startChat(let command):
                sendButton(command.title) { controller.run(command) }
            case .sendFollowUp:
                sendButton("Send", action: controller.sendFollowUp)
            }
        }
        .animation(reduceMotion ? nil : .paletteQuick, value: button == .dictation)
        .buttonStyle(.plain)
        .labelStyle(.iconOnly)
        .padding(.trailing, PaletteBarMetrics.listInset)
    }

    private func sendButton(_ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(title, systemImage: "arrow.up")
                .paletteBarButton(on: PaneInk.action)
        }
        .help(title)
        .transition(.opacity)
    }
}

extension PaletteDictation.Phase {
    fileprivate var symbol: String {
        switch self {
        case .idle, .starting: "mic"
        case .recording, .transcribing, .landed: "stop.fill"
        }
    }
}
