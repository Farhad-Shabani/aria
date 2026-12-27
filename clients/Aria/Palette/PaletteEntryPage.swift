import SwiftUI

struct PaletteEntryPage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var history: HistoryState

    var body: some View {
        PaletteAskBars(controller: controller) {
            title
        } detail: {
            if controller.tabs != nil {
                Text(controller.transcriptTime)
            } else if let entry = history.detail {
                Text(entry.placeAndTime)
            }
        } content: {
            content.disabled(history.isClearing)
        } bottom: {
            PaletteFooter {
                footerNote
            } actions: {
                actions
            }
        }
        .overlay(alignment: .bottomTrailing) { PaletteActionsMenu(controller: controller, history: history) }
        .confirmingDeletion(of: $controller.deletion, perform: controller.delete)
        .announcingNotes(of: history)
    }

    @ViewBuilder
    private var title: some View {
        if let entry = history.detail, entry.id == controller.model.renamingID {
            PaletteTitleField(controller: controller, placeholder: entry.untitledHeading, style: .headline)
        } else if controller.tabs != nil {
            Text(controller.transcriptTitle)
        } else {
            Text(history.detail?.heading ?? "History")
        }
    }

    @ViewBuilder
    private var content: some View {
        if let entry = history.detail {
            if let tabs = controller.tabs {
                if controller.model.transcript?.isLoading == true {
                    PalettePageProgress("Loading…")
                } else {
                    TranscriptTabContent(
                        tabs: tabs, reader: controller.reader, text: entry.text, note: controller.note,
                        copyCode: history.copy(text:),
                        actions: .init(retry: controller.retryNote, cancel: controller.cancelNote))
                }
            } else {
                PaletteEntryDetail(
                    entry: entry, thread: controller.model.threadResults(of: entry.id),
                    focus: controller.model.focusedResult(on: entry.id)?.id, copy: history.copy(text:))
            }
        } else if history.isLoadingDetail {
            PalettePageProgress("Loading…")
        }
    }

    @ViewBuilder
    private var footerNote: some View {
        if let error = controller.reader.error ?? history.error?.message {
            NoticeText(notice: error)
        } else if let notice = history.notice {
            Text(notice)
        } else if let entry = history.detail, entry.isRegenerating || history.regeneratingID == entry.id {
            PaletteFooterProgress("Transcribing…")
        } else if let entry = history.detail {
            if controller.tabs == nil {
                Text(entry.facts)
            } else if controller.reader.lines(over: entry.text) == nil, let note = PaletteEntryDetail.note(on: entry) {
                Text(note).help(note)
            } else if let note = entry.warning {
                Text(note).help(note)
            } else if let duration = entry.duration {
                Text(Duration.seconds(duration.rounded()).lengthLabel)
            }
        }
    }

    @ViewBuilder
    private var actions: some View {
        if controller.model.isRenaming {
            PaletteTitleActions(controller: controller)
        } else {
            let actions = controller.actions
            PaletteFooterActions(actions: actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
            if let title = controller.returnTitle {
                if !actions.isEmpty { BarDivider() }
                PanelFooterButton(title: title, key: .return) { controller.returnOnFollowUp() }
                    .disabled(!controller.canReturnOnFollowUp)
            }
        }
    }
}
