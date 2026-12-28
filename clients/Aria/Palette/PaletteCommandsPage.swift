import SwiftUI

struct PaletteCommandsPage: View {
    @ObservedObject var controller: PaletteController
    @ObservedObject var systemTranscription: SystemTranscriptionStatus
    @ObservedObject var history: HistoryState
    @ObservedObject var unsaved: UnsavedTranscripts
    @ObservedObject var chats: Chats
    @ObservedObject var microphones: Microphones
    var announce: @MainActor (String) -> Void = NSAccessibility.announce
    @State private var announcedID: String?
    /// A section picked but not yet said.
    @State private var unspokenSection: String?
    private static let skillLoadFailure = "Couldn’t load skills. Retype / to try again."

    var body: some View {
        PaletteBars {
            HStack(spacing: 0) {
                searchField
                if let button = controller.inputButton {
                    PaletteInputButton(controller: controller, button: button)
                        .disabled(controller.isStartingChat)
                }
            }
        } subheader: {
            if let list = controller.model.sectionList {
                HStack {
                    PaletteSectionPills(list: list, selected: controller.model.section) { section in
                        controller.model.show(section: section)
                    }
                    Spacer(minLength: 0)
                    announcement
                }
                .paletteSubheader()
            }
        } content: {
            commandList
                .confirmingDeletion(of: $controller.deletion, perform: controller.delete)
                .confirmingDeletion(of: $controller.chatDeletion, perform: controller.deleteChat)
                .confirmingDeletion(of: $controller.sessionDeletion, perform: controller.delete)
                .asksConsent(for: $controller.changingServer, { .modelServer("\($0.name) on \($0.source)") }) {
                    controller.saveModel($0, changeServer: true)
                }
        } bottom: {
            PaletteFooter {
                footerNote
            } actions: {
                if controller.model.isRenaming {
                    PaletteTitleActions(controller: controller)
                } else {
                    // Secondary actions, then the one Return runs, pinned to
                    // the right edge so it stays put as the selection moves.
                    let actions = controller.actions
                    PaletteFooterActions(
                        actions: actions, perform: controller.perform, toggleMenu: controller.toggleMenu)
                    if let primaryAction = controller.returnTitle {
                        if !actions.isEmpty {
                            BarDivider()
                        }
                        PanelFooterButton(
                            title: primaryAction, key: .return,
                            alternateKey: controller.tabChoosesSelected ? .tab : nil
                        ) { controller.chooseSelected() }
                        .disabled(!controller.canChooseSelected)
                    }
                }
            }
        }
        .overlay(alignment: .bottomTrailing) { PaletteActionsMenu(controller: controller, history: history) }
        .confirmationDialog(
            "Clear All History?", isPresented: $controller.model.isConfirmingClear, titleVisibility: .visible
        ) {
            Button("Clear All History", role: .destructive) { controller.clearHistory() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text(
                "All dictations, transcripts, and chats will be deleted for good, with their files, recordings, "
                    + "notes, and prompt results. Unsaved transcripts and your assistant’s own records of chats stay."
            )
        }
        .confirmationDialog(
            "Send without searching history?",
            isPresented: Binding(
                get: { controller.unsearchedChat != nil }, set: { if !$0 { controller.unsearchedChat = nil } }),
            titleVisibility: .visible, presenting: controller.unsearchedChat
        ) { command in
            Button("Send to \(command.detail ?? "Your Assistant")") { controller.run(command) }
            Button("Cancel", role: .cancel) {}
        } message: { _ in
            Text("Aria couldn’t check for matches. Send the search text as a new chat?")
        }
        .asksConsent(for: $controller.model.askedSetting, in: controller.allSettings)
        .announcingNotes(of: history)
        .onChange(of: controller.model.listing == .settings ? controller.model.setting : nil) { previous, setting in
            // A new selection speaks for itself. This speaks for a change to the row in place.
            guard let previous, let setting, previous.id == setting.id,
                previous.control.value != setting.control.value
                    || previous.control.offReason != setting.control.offReason
            else { return }
            announce(PaletteItem.command(.setting(setting)).spokenTitle)
        }
        .onChange(of: controller.settingFailure) { _, failure in
            if let failure { announce(failure) }
        }
        .onChange(of: controller.model.isInSettings ? controller.settingNotice : nil) { _, notice in
            if let notice { announce(notice) }
        }
        .onChange(of: controller.model.headerAnnouncement, initial: true) { previous, item in
            guard let item, item.id != announcedID else { return }
            announcedID = item.id
            if previous != item { announce(item.summary) }
        }
        .onChange(of: controller.dictation.failure) { _, failure in
            if let failure { announce(failure) }
        }
        .onChange(of: controller.model.promptFailure) { _, failure in
            if let failure { announce(failure.message) }
        }
        .onChange(of: controller.model.dictionaryNotice) { _, notice in
            if let notice { announce(notice.message) }
        }
        .onChange(of: controller.model.modelDiscoveryFailure) { _, failure in
            if let failure { announce(failure) }
        }
        .onChange(of: controller.model.modelSaveFailure) { _, failure in
            if let failure { announce(failure.message) }
        }
        .onChange(of: controller.model.skillLoad) { _, load in
            guard load == .failed, controller.model.commandSearch.searchesCommandsOnly else { return }
            announce(Self.skillLoadFailure)
        }
        .onChange(of: controller.model.chatGuide) { _, guide in
            // The list empties, so no selected row speaks for the chip.
            guard let guide else { return }
            announce("\(PaletteItem.command(.useGuide(guide)).spokenTitle). \(placeholder)")
        }
        .onChange(of: unsaved.listFailure) { _, failure in
            if let failure { announce(failure) }
        }
        .onChange(of: chats.lastOutcome) { _, outcome in
            if let outcome { announce(outcome.announcement) }
        }
        .task(id: controller.model.isListingMicrophones) {
            if controller.model.isListingMicrophones { await microphones.run() }
        }
        .task(id: controller.model.catalogVisit) {
            if let visit = controller.model.catalogVisit, controller.model.isLoadingModels {
                await controller.loadModels(from: visit)
            }
        }
    }

    private var searchField: some View {
        HStack(spacing: 10) {
            Image(systemName: "magnifyingglass")
                .font(.title3)
                .foregroundStyle(.secondary)
                .frame(width: PaletteRowMetrics.symbolWidth)
                .accessibilityHidden(true)
            if let guide = controller.model.chatGuide {
                PaletteTag(title: guide.name, symbol: guide.symbol)
                    .help("Esc removes it.")
            } else if let input = controller.model.input {
                PaletteTag(title: input.name, symbol: input.kind.symbol)
                    .help("Prompts run on this. Esc removes it.")
                    .accessibilityLabel("Prompt input: \(input.name)")
            } else if controller.model.listing == .settings {
                PaletteTag(title: "Settings", symbol: PaletteCommand.settings.symbol)
                    .help("Esc goes back.")
            } else if case .options = controller.model.listing, let setting = controller.model.setting {
                PaletteTag(title: setting.title, symbol: setting.symbol)
                    .help("Esc goes back.")
            } else if controller.model.listing == .models {
                PaletteTag(title: "Model", symbol: PaletteCommand.chooseAssistantModel.symbol)
                    .help("Esc goes back.")
            } else if controller.model.listing == .dictionary {
                PaletteTag(title: "Dictionary", symbol: PaletteCommand.dictionary.symbol)
                    .help("Esc goes back.")
            } else if controller.model.listing == .missingTranscripts {
                PaletteTag(title: "Missing Transcripts", symbol: HistorySection.systemTranscription.symbol)
                    .help("Esc goes back.")
            } else if let section = controller.model.section {
                PaletteTag(title: section.title, symbol: nil)
                    .help("Esc goes back.")
            }
            PaletteSearchField(controller: controller, placeholder: placeholder)
            if controller.model.sectionList == nil { announcement }
        }
        .padding(.horizontal, PaletteBarMetrics.leading)
    }

    private var commandList: some View {
        ScrollViewReader { proxy in
            let items = controller.model.items
            let selected = controller.model.selected
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(Array(items.enumerated()), id: \.element.id) { index, item in
                        // One view per element, so the lazy stack needn't build every row to count them.
                        VStack(alignment: .leading, spacing: 0) {
                            if let day = PaletteModel.dayStarting(at: index, in: items) {
                                Text(HistoryDay.title(for: day))
                                    .font(.caption.weight(.semibold))
                                    .foregroundStyle(PaneInk.dim)
                                    .padding(.horizontal, PaletteRowMetrics.padding)
                                    .padding(.top, index == 0 ? 0 : 10)
                                    .padding(.bottom, 4)
                                    .accessibilityAddTraits(.isHeader)
                            }
                            row(item, isSelected: item == selected)
                                .id(item.id)
                                .onContinuousHover { phase in
                                    guard case .active = phase, controller.model.hoverSelects(item.id) else { return }
                                    controller.model.select(item.id)
                                }
                                .onAppear {
                                    if let entry = item.historyItem { history.loadMore(after: entry.id) }
                                }
                        }
                    }
                }
                .padding(.horizontal, PaletteBarMetrics.listInset)
                .paletteScrollBar()
            }
            // Scrolling to a row respects content margins but ignores list padding.
            .contentMargins(.vertical, PaletteBarMetrics.listInset, for: .scrollContent)
            .overlay {
                if items.isEmpty && (!controller.model.searchesHistory || !history.isLoading) {
                    if controller.model.chatGuide != nil {
                        ContentUnavailableView("Type a Message", systemImage: "bubble.left")
                    } else if controller.model.commandSearch.searchesCommandsOnly,
                        controller.model.skillLoad == .loading
                    {
                        ProgressView("Loading skills…")
                    } else if controller.model.isLoadingModels {
                        ProgressView("Loading models…")
                    } else if controller.model.areModelsUnavailable {
                        ContentUnavailableView("Models Unavailable", systemImage: "sparkles")
                    } else if let hint = controller.model.optionsHint {
                        ContentUnavailableView(hint, systemImage: "pencil")
                    } else if controller.model.input != nil && controller.model.query.isEmpty {
                        ContentUnavailableView("No Prompts", systemImage: "text.bubble")
                    } else {
                        ContentUnavailableView("No Matches", systemImage: "magnifyingglass")
                    }
                }
            }
            .modifier(
                PaletteLiveRowAnnouncement(
                    command: selected?.command, isFinishing: systemTranscription.isFinishing, announce: announce)
            )
            .onChange(of: Place(controller.model, rowID: selected?.id)) { previous, place in
                history.forgetCopied()
                if let id = place.rowID { proxy.scrollTo(id) }
                if previous.listTitle != place.listTitle {
                    unspokenSection = nil
                } else if previous.section != place.section {
                    unspokenSection = controller.model.sectionList?.title(of: place.section)
                }
                guard previous.rowID != place.rowID || unspokenSection != nil else { return }
                // Said with its first row, since a second announcement cuts off the first.
                if unspokenSection != nil, place.awaitsHistory { return }
                let spoken = [unspokenSection, selected?.spokenTitle].compactMap(\.self)
                unspokenSection = nil
                if !spoken.isEmpty { announce(spoken.joined(separator: ", ")) }
            }
        }
    }

    private var placeholder: String {
        if controller.model.chatGuide != nil { return "Message \(controller.model.assistantName ?? "your assistant")" }
        if controller.model.listing == .models { return "Search models or assistants" }
        if controller.model.isListingMicrophones { return "Search microphones" }
        if controller.model.listing == .settings { return "Search settings" }
        if case .options = controller.model.listing { return controller.model.optionsHint ?? "Search options" }
        if controller.model.listing == .dictionary { return "Search your dictionary" }
        if controller.model.listing == .missingTranscripts { return "Search missing transcripts" }
        if controller.model.input != nil { return "Search prompts" }
        if controller.model.section != nil { return "Search" }
        if controller.model.commandSearch.searchesCommandsOnly { return "Search commands, prompts, and skills" }
        return controller.model.keepsHistory
            ? "Type / for commands, search history, or start a chat"
            : "Type / for commands or start a chat"
    }

    @ViewBuilder
    private func row(_ item: PaletteItem, isSelected: Bool) -> some View {
        switch item {
        case .command(let command):
            PaletteCommandRow(
                command: command, isSelected: isSelected,
                isSymbolAnimating: command.action == .showLiveTranscript && systemTranscription.isHearing
            ) { controller.run(command) }
            .disabled(command.action == .startTranscription && systemTranscription.isStarting)
        case .entry(let entry) where entry.id == controller.model.renamingID:
            PaletteEntryRow(
                entry: entry, symbol: entry.kind.symbol, isSelected: isSelected,
                titleField: PaletteTitleField(controller: controller, placeholder: entry.untitledName)
            ) {}
        case .entry(let entry):
            PaletteEntryRow(
                entry: entry, symbol: entry.kind.symbol, isSelected: isSelected,
                origin: controller.model.missingSession(of: entry.id)?.title,
                name: controller.model.liveName(of: entry),
                replying: chats.replying(quoting: entry.id) != nil
                    ? PaletteReplyingBadge { controller.openReplying(quoting: entry.id) } : nil,
                thread: thread(for: entry)
            ) { controller.choose(item) }
        case .chat(let chat):
            // No results badge: a chat's prompt results show with each ask on the chat page.
            // The row names the assistant, since the chat page shows the folder.
            let isRenaming = controller.model.renaming == .chat(chat.key)
            PaletteEntryRow(
                entry: chat.newest, symbol: "bubble.left.and.bubble.right", isSelected: isSelected,
                origin: controller.assistantName(of: chat.key), name: chat.name,
                titleField: isRenaming
                    ? PaletteTitleField(controller: controller, placeholder: chat.newest.name) : nil,
                replying: chats.replying(chat.key) != nil ? PaletteReplyingBadge { controller.choose(item) } : nil
            ) { controller.choose(item) }
        case .result(let result):
            PaletteResultRow(result: result, isSelected: isSelected) { controller.choose(item) }
        case .unsaved(let transcript):
            PaletteUnsavedRow(
                title: UnsavedTranscripts.title,
                detail: [
                    unsaved.saveNote(on: transcript),
                    transcript.startedAt.formatted(date: .abbreviated, time: .shortened),
                ].compactMap(\.self).joined(separator: " · "), isSelected: isSelected
            ) { controller.choose(item) }
        case .session(let session):
            PaletteUnsavedRow(
                title: session.title, detail: session.rowDetail(now: .now), isFinishing: session.isFinishing,
                isSelected: isSelected
            ) { controller.choose(item) }
            .onChange(of: session, initial: true) { controller.sawDeadline(of: session) }
        case .missingTranscripts(let count):
            PaletteUnsavedRow(title: SavedSession.missingTitle(count: count), detail: "", isSelected: isSelected) {
                controller.choose(item)
            }
        }
    }

    @ViewBuilder
    private var announcement: some View {
        if let item = controller.model.headerAnnouncement {
            PaletteAnnouncementRow(
                item: item, open: { controller.showSettings(.row(item.destination)) },
                dismiss: { controller.announcements.dismiss(item) })
        }
    }

    @ViewBuilder
    private var dictionaryNote: some View {
        if let notice = controller.model.dictionaryNotice {
            DictionaryNoticeText(notice: notice)
        } else if let words = controller.model.dictionaryWords {
            if words.isEmpty { Text("Type a word to add it.") }
        } else {
            NoticeText(notice: "Aria couldn’t read your dictionary.")
        }
    }

    private func thread(for entry: HistoryItem) -> PaletteThreadBadge? {
        guard entry.resultCount > 0 else { return nil }
        return PaletteThreadBadge(
            count: entry.resultCount, isOpen: controller.model.isThreadOpen(of: entry.id)
        ) { controller.toggleThread(of: entry) }
    }

    @ViewBuilder
    private var footerNote: some View {
        if let failure = controller.dictation.failure {
            NoticeText(notice: failure)
        } else if controller.isStartingChat {
            PaletteFooterProgress("Starting chat…")
        } else if controller.model.chatGuide != nil {
            Text("Esc to go back")
        } else if controller.model.listing == .models {
            if controller.isSavingModel {
                PaletteFooterProgress("Saving…")
            } else if let failure = controller.model.modelSaveFailure?.message ?? controller.model.modelDiscoveryFailure
            {
                NoticeText(notice: failure)
            } else if controller.model.isLoadingModels && !controller.model.items.isEmpty {
                PaletteFooterProgress("Loading models…")
            }
            Button("Assistant Settings…") { controller.showSettings(.row(.assistant)) }
                .buttonStyle(.link)
        } else if controller.model.isInSettings, let failure = controller.settingFailure {
            NoticeText(notice: failure)
        } else if controller.model.isInSettings, controller.allSettings.isSaving {
            PaletteFooterProgress("Saving…")
        } else if controller.model.isInSettings, let notice = controller.settingNotice {
            Text(notice).help(notice)
        } else if let setting = controller.model.setting {
            if let failure = setting.control.failure {
                NoticeText(notice: failure)
            } else if let explanation = setting.control.explanation {
                Text(explanation).help(explanation)
            }
        } else if controller.model.listing == .dictionary {
            dictionaryNote
        } else if systemTranscription.isStarting {
            PaletteFooterProgress("Starting…")
        } else if systemTranscription.didFailToStart {
            NoticeText(notice: SystemTranscriptionStatus.startFailure)
        } else if systemTranscription.didFailToStop {
            NoticeText(notice: SystemTranscriptionStatus.stopFailure)
        } else if let failure = systemTranscription.requestFailure {
            NoticeText(notice: failure)
        } else if let error = unsaved.error {
            NoticeText(notice: error)
        } else if let failure = controller.model.promptFailure {
            NoticeText(notice: failure.message)
        } else if let notice = controller.model.dictionaryNotice {
            DictionaryNoticeText(notice: notice)
        } else if let failure = chats.lastStop?.failure {
            NoticeText(notice: failure)
        } else if controller.model.commandSearch.searchesCommandsOnly {
            switch controller.model.skillLoad {
            case .failed:
                NoticeText(notice: Self.skillLoadFailure)
            case .loading where !controller.model.items.isEmpty:
                PaletteFooterProgress("Loading skills…")
            case .loading, .idle:
                Text("Esc to search everything")
            }
        } else if let failure = unsaved.listFailure {
            // Unsaved transcripts appear when history is off, so this outranks it.
            NoticeText(notice: failure)
        } else if let failure = systemTranscription.failure, history.error == nil, history.notice == nil,
            !history.isClearing
        {
            TranscriptionFailureNote(failure: failure, dismiss: systemTranscription.dismissFailures)
        } else if !controller.model.keepsHistory {
            Text(LocalizedStringKey(PaletteModel.historyOffNotice))
        } else if let error = history.error {
            NoticeText(notice: error.message)
        } else if history.isClearing {
            PaletteFooterProgress("Clearing…")
        } else if let notice = history.notice {
            Text(notice)
        } else if controller.model.setupSteps > 0 {
            // Outranks Searching…, which only flickers by.
            FinishSetupButton(steps: controller.model.setupSteps) { controller.run(.finishSetup) }
        } else if history.isLoading {
            PaletteFooterProgress("Searching…")
        }
    }

}

private struct FinishSetupButton: View {
    let steps: Int
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: 6) {
                Text(SettingsPane.finishSetup.title)
                CountBadge(count: steps).controlSize(.small)
            }
            .frame(minHeight: PaneMetrics.pillHeight)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

/// A failure shows as one, and anything else as plain text.
private struct DictionaryNoticeText: View {
    let notice: PaletteModel.DictionaryNotice

    var body: some View {
        switch notice {
        case .done(let edit): Text(edit.message)
        case .failed(let message): NoticeText(notice: message)
        }
    }
}

/// Where the selection is, which VoiceOver can't follow while focus stays in the field.
private struct Place: Equatable {
    let listTitle: String?
    let section: PaletteSection?
    let rowID: PaletteItem.ID?
    let awaitsHistory: Bool

    init(_ model: PaletteModel, rowID: PaletteItem.ID?) {
        listTitle = model.sectionList?.title
        section = model.section
        self.rowID = rowID
        awaitsHistory = model.awaitsHistory
    }
}

private struct PaletteTag: View {
    private static let maxWidth: CGFloat = 160

    let title: String
    let symbol: Symbol?

    var body: some View {
        HStack(spacing: 4) {
            if let symbol {
                Image(symbol).accessibilityHidden(true)
            }
            Text(title).lineLimit(1)
        }
        .font(.callout)
        .padding(.horizontal, 10)
        .padding(.vertical, 4)
        .background(PaneInk.chip, in: Capsule())
        // Its own width, up to the cap, so the field starts right after it.
        .frame(maxWidth: Self.maxWidth, alignment: .leading)
        .fixedSize()
    }
}
