import SwiftUI

struct PaletteLiveRowAnnouncement: ViewModifier {
    let command: PaletteCommand?
    let isFinishing: Bool
    let announce: @MainActor (String) -> Void

    func body(content: Content) -> some View {
        content.onChange(of: command?.action == .showLiveTranscript ? command : nil) { previous, current in
            // The call pill already announces pause and resume.
            guard let previous, let current, previous.title != current.title || isFinishing else { return }
            announce(PaletteItem.command(current).spokenTitle)
        }
    }
}
