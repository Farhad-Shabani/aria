import SwiftUI

/// One action's shortcut: its Aria key combo, a recorded chord, or off.
struct HotkeyRecorder: View {
    let title: String
    let hotkey: Aria_Daemon_V1_Shortcut
    /// The Aria key combo in words.
    let gesture: String
    @ObservedObject var binding: ChordBinding
    let check: (Chord) async throws -> Void
    let set: (ShortcutBinding?) -> Void

    var body: some View {
        if case .combo = hotkey.storedBinding {
            LabeledContent(title) {
                HStack {
                    ClearShortcutButton { set(nil) }
                    Text(gesture)
                }
            }
        } else {
            ChordRecorder(title: title, chord: hotkey.storedChord, isInUse: binding.wasRefused, check: check) {
                set(.chord($0))
            } clear: {
                set(nil)
            }
        }
    }
}
