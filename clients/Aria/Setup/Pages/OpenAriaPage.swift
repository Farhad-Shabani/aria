import SwiftUI

struct OpenAriaPage: View {
    @ObservedObject var state: SetupState
    /// Nil when the daemon hasn't said what the shortcut is.
    let shortcut: Aria_Daemon_V1_Shortcut?

    var body: some View {
        // Try Dictation teaches dictation and, once the Aria key works, Ask, so this step names only the shortcut.
        // Centered under the keys and their name, so the card reads as one caption.
        CardRow {
            VStack(spacing: 4) {
                Text("Search commands, prompts, and history.")
                switch shortcut?.storedBinding {
                case .combo:
                    if !state.isHotkeyReady {
                        AriaKeyAccessNote(keyState: state.ariaKeyState).font(.callout)
                    }
                case .chord:
                    EmptyView()
                case nil:
                    Text(
                        isOff
                            ? "The shortcut is off. Turn it on in Settings > Shortcuts."
                            : "Find the shortcut in Settings > Shortcuts."
                    )
                    .setupNote()
                }
            }
            .multilineTextAlignment(.center)
            .frame(maxWidth: .infinity)
        }
        if let notice = state.installNotice {
            CardRow { NoticeText(notice: notice).font(.callout) }
        }
    }

    /// A binding this build can't read isn't off.
    private var isOff: Bool {
        shortcut.map { $0.binding == nil } ?? false
    }
}
