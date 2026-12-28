import SwiftUI

struct PaletteView: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var systemTranscription: SystemTranscriptionStatus
    let setup: SetupStatus
    let history: HistoryState
    @ObservedObject var unsaved: UnsavedTranscripts

    var body: some View {
        Group {
            switch controller.model.page {
            case .commands:
                PaletteCommandsPage(
                    controller: controller, systemTranscription: systemTranscription, history: history,
                    unsaved: unsaved, chats: controller.chats, microphones: controller.microphones)
            case .liveTranscript:
                PaletteLivePage(
                    controller: controller, systemTranscription: systemTranscription, setup: setup, history: history)
            case .phonePairing:
                if let pairing = controller.phonePairing {
                    PalettePhonePage(controller: controller, pairing: pairing)
                }
            case .chat:
                PaletteChatPage(
                    controller: controller, chats: controller.chats, history: history)
            case .entry: PaletteEntryPage(controller: controller, history: history)
            case .result: PaletteResultPage(controller: controller, run: controller.promptRun, history: history)
            case .prompt:
                if let draft = Binding($controller.model.draft) {
                    PalettePromptPage(controller: controller, draft: draft)
                }
            case .stats:
                PaletteStatsPage(
                    controller: controller, stats: controller.stats, settings: controller.allSettings)
            case .unsaved(let transcript):
                PaletteUnsavedPage(
                    controller: controller, unsaved: unsaved, systemTranscription: systemTranscription,
                    transcript: transcript)
            }
        }
        .environment(\.audioLevel, systemTranscription.isHearing ? systemTranscription.level : nil)
        .environment(\.noticeStyle, AnyShapeStyle(PaneFailure()))
        // Every page is inside this view, so each error is announced once.
        .onChange(of: unsaved.error) { _, error in
            if let error { NSAccessibility.announce(error) }
        }
        .frame(width: PalettePanel.size.width, height: PalettePanel.size.height)
    }
}
