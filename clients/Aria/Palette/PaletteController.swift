import Carbon.HIToolbox
import Combine
import SwiftUI
import UniformTypeIdentifiers
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "Palette")

/// Opens and closes the palette, and runs what is chosen in it.
@MainActor
final class PaletteController: ObservableObject {
    @Published var model = PaletteModel()
    let dictation: PaletteDictation
    let promptRun: PromptRunner
    /// The entry waiting on its delete to be confirmed.
    @Published var deletion: HistoryItem?
    /// The chat waiting on its delete to be confirmed.
    @Published var chatDeletion: ChatKey?
    @Published var sessionDeletion: SavedSession?
    @Published var changingServer: ModelChoice?
    @Published var unsearchedChat: PaletteCommand?
    @Published private(set) var isSavingModel = false
    /// Where Return types text: the app in front when the palette opened.
    private(set) var frontApp: NSRunningApplication?
    private(set) lazy var chord = ChordBinding { [weak self] in self?.press() }
    let systemTranscription: SystemTranscriptionStatus
    let history: HistoryState
    let chats: Chats
    let unsaved: UnsavedTranscripts
    private let endedSessions: EndedSessions
    private let transcriptChats: TranscriptChats
    /// The chat last begun on a transcript, with the transcript's entry, until its first reply.
    private var quoting: (chat: Chat.ID, entry: UInt64)?
    /// Chats begun on a transcript that aren't linked to it, with the transcript's entry: each until
    /// it has a name, and one whose quote was refused.
    private var unlinkedChats: [Chat.ID: UInt64] = [:]
    /// `nil` until the app tracks it.
    private(set) var phonePairing: PhonePairing?
    let allSettings: AllSettings
    let stats: StatsState
    /// Shared with the Settings window. The palette refreshes it only while it lists the microphones.
    var microphones: Microphones { allSettings.microphones }
    var listSkills: () async throws -> [ChatGuide] = ChatClient.listChatSkills
    var tabMovesFocus: @MainActor () -> Bool = { NSApplication.shared.isFullKeyboardAccessEnabled }
    let reader: TranscriptReader

    private let prompts: PromptHotkeys
    private let ask: PressController
    private let openSettings: @MainActor (SettingsPaneRequest.Destination?) -> Void
    let announcements: ReleaseAnnouncements
    private let openSetup: @MainActor () -> Void
    private let setup: SetupStatus
    private var settingsHealth: SettingsHealth { allSettings.health }
    /// Shows in the pill how typing went, once the palette is gone.
    private let delivered: @MainActor (Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) -> Void
    private let readPromptFile: @MainActor (URL) async throws -> PromptDraft.Contents
    private let promptChanges: PromptChanges
    private let openedByShortcut: @MainActor () -> Void
    private lazy var panel = PalettePanel(
        resignedKey: { [weak self] in self?.close(returningFocus: false) },
        pressed: { [weak self] event in self?.press(event) ?? false },
        followsPointer: { [weak self] follows in self?.followPointer(follows) })
    private var gesture = PaletteGesture()
    private var chordChange: AnyCancellable?
    private var historySettingChange: AnyCancellable?
    private var statsOfferChange: AnyCancellable?
    private var assistantChange: AnyCancellable?
    private var modelChange: AnyCancellable?
    private var systemTranscriptionChange: AnyCancellable?
    private var transcriptFileChange: AnyCancellable?
    private var visitChange: AnyCancellable?
    private var dictationChange: AnyCancellable?
    private var draftChange: AnyCancellable?
    private var transcriptChange: AnyCancellable?
    private var unsavedChange: AnyCancellable?
    private var transcriptExit: (visit: PaletteModel.Visit, destination: PaletteModel.TranscriptDestination)?
    private var sessionsChange: AnyCancellable?
    private var searchChange: AnyCancellable?
    private var readerChange: AnyCancellable?
    private var sessionChange: AnyCancellable?
    private var linkChange: AnyCancellable?
    private var namedChatChange: AnyCancellable?
    private var tabsChange: AnyCancellable?
    private var noteChange: AnyCancellable?
    private var entriesChange: AnyCancellable?
    private var openedEntryChange: AnyCancellable?
    private var filterChange: AnyCancellable?
    private var commandSearchChange: AnyCancellable?
    private var matchesChange: AnyCancellable?
    private var unsavedSearchChange: AnyCancellable?
    private var pageChange: AnyCancellable?
    private var replyChange: AnyCancellable?
    private var promptsChange: AnyCancellable?
    private var setupChange: AnyCancellable?
    private var announcementChange: AnyCancellable?
    private var upgradeChange: AnyCancellable?
    /// Nil until the open palette lists settings, since they change with much else.
    private var settingsChange: AnyCancellable?
    private var settingsStatusChange: AnyCancellable?
    private var poller: StatusPoller?
    /// Where Edit Prompt finds a prompt. `nil` until the app tracks the settings.
    private var settings: DaemonSettings?
    /// The prompts that are on, in Settings order, as the settings last said.
    private var enabledPrompts: [Aria_Daemon_V1_Prompt] = []
    private var savingDraft: Task<Void, Never>?
    /// Fetches an entry's text to type.
    private var typing: Task<Void, Never>?
    private var readingThread: Task<Void, Never>?
    @Published private var starting: Task<Void, Never>?
    var isStartingChat: Bool { starting != nil }
    /// Reads the prompt Edit Prompt opens.
    private var editing: Task<Void, Never>?
    private var namingAssistants: Task<Void, Never>?
    private var loadingSkills: Task<Void, Never>?
    @Published private var dictionaryEdit: Task<Void, Never>?

    init(
        prompts: PromptHotkeys, ask: PressController, systemTranscription: SystemTranscriptionStatus,
        history: HistoryState, chats: Chats, unsaved: UnsavedTranscripts, endedSessions: EndedSessions,
        transcriptChats: TranscriptChats, events: DaemonEvents, setup: SetupStatus,
        allSettings: AllSettings, stats: StatsState, announcements: ReleaseAnnouncements,
        reader: TranscriptReader = .live(),
        openSettings: @escaping @MainActor (SettingsPaneRequest.Destination?) -> Void,
        openSetup: @escaping @MainActor () -> Void,
        delivered: @escaping @MainActor (Result<Aria_Daemon_V1_DeliveryOutcome, any Error>) -> Void,
        openedByShortcut: @escaping @MainActor () -> Void,
        dictation: PaletteDictation = PaletteDictation(),
        readPromptFile: @escaping @MainActor (URL) async throws -> PromptDraft.Contents = {
            try await ChatClient.getPrompt(file: $0)
        },
        promptChanges: PromptChanges = PromptChanges()
    ) {
        self.prompts = prompts
        self.ask = ask
        self.systemTranscription = systemTranscription
        self.history = history
        self.chats = chats
        self.unsaved = unsaved
        self.endedSessions = endedSessions
        self.transcriptChats = transcriptChats
        self.dictation = dictation
        self.openSettings = openSettings
        self.announcements = announcements
        self.openSetup = openSetup
        self.openedByShortcut = openedByShortcut
        self.setup = setup
        self.allSettings = allSettings
        self.stats = stats
        self.delivered = delivered
        self.readPromptFile = readPromptFile
        self.promptChanges = promptChanges
        self.reader = reader
        promptRun = PromptRunner(effects: .live)
        events.onChat { [weak self] event in self?.promptRun.apply(event) }
        events.onDictation { [weak self] event in
            guard let self else { return }
            // Restore focus before checking where dictation will type.
            if event?.stage == .recording { panel.returnKeysToField() }
            dictation.apply(event, typesHere: panel.isEditingField)
        }
        settingsStatusChange = settingsHealth.$status
            .removeDuplicates()
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                guard let self else { return }
                objectWillChange.send()
                // The file changed, or the daemon came back.
                if settingsChange != nil {
                    Task { [allSettings] in await allSettings.refreshKeys() }
                }
            }
        dictationChange = dictation.objectWillChange.sink { [weak self] in self?.objectWillChange.send() }
        // A run's reply is saved under its entry, so the entry's count, its
        // open thread, and the chat ask saved as that entry catch up.
        replyChange =
            promptRun.$result
            .compactMap { result -> (ticket: UInt64?, entry: UInt64)? in
                guard let result, result.source != nil, case .replied = result.state else { return nil }
                return (result.ticket, result.input.id)
            }
            .removeDuplicates { $0.ticket == $1.ticket }
            .sink { [weak self] reply in
                guard let self else { return }
                history.refresh()
                reloadThread()
                chats.countResult(on: reply.entry)
            }
        pageChange =
            $model
            .map(\.page)
            .removeDuplicates()
            .sink { [history] page in
                history.forgetCopied()
                // A transcript stays open under its chat.
                if page != .entry, page != .chat { history.closeEntry() }
            }
        visitChange =
            $model
            .map { ($0.visit, $0.query) }
            .removeDuplicates(by: ==)
            .sink { [weak self] _ in self?.cancelPageWork() }
        draftChange =
            $model
            .map { ($0.canDictate, $0.listing, $0.followUp) }
            .removeDuplicates(by: ==)
            .sink { [weak self] _ in self?.dictation.cancel() }
        systemTranscriptionChange = systemTranscription.$isRunning
            .removeDuplicates()
            .sink { [weak self] isRunning in self?.model.replace(isSystemTranscriptionRunning: isRunning) }
        transcriptFileChange = systemTranscription.$transcriptFile
            .removeDuplicates()
            .sink { [weak self] file in self?.model.transcriptFile = file }
        transcriptChange = systemTranscription.$transcript
            .sink { [weak self] transcript in
                // At rest no line is marked, and a write would publish the model on every segment.
                guard let self, !model.lineSelection.isResting else { return }
                model.lineSelection.follow(transcript.lineIDs)
            }
        endedSessions.lastTranscriptInvalidated = { [weak self] in
            guard let self, model.page == .liveTranscript, !systemTranscription.isRunning else { return }
            model.show(.commands)
        }
        announcementChange = announcements.$unread
            .sink { [weak self] in self?.model.announcement = $0 }
        upgradeChange = setup.$speechModels
            .map(\.upgrade)
            .removeDuplicates()
            .sink { [weak self] in self?.model.replace(upgrade: $0) }
        unsavedChange = unsaved.$transcripts
            .sink { [weak self] transcripts in
                guard let self else { return }
                let destination = transcriptExit.flatMap { $0.visit == model.visit ? $0.destination : nil }
                model.replace(unsaved: transcripts, destination: destination ?? .previousSearch)
            }
        matchesChange = unsaved.$matches
            .sink { [weak self] matches in self?.model.replace(matches: matches) }
        sessionsChange = unsaved.$sessions
            .sink { [weak self] sessions in
                guard let self else { return }
                let left = Set(model.sessions.map(\.id)).subtracting(sessions.map(\.id))
                model.replace(sessions: sessions)
                // Finishing, restoring, or deleting a session changes history.
                if !left.isEmpty { history.systemTranscriptionChanged() }
            }
        searchChange =
            $model
            .map { ($0.query, $0.listing) }
            .removeDuplicates(by: ==)
            .dropFirst()
            .sink { [weak self] _ in self?.unsaved.clearError() }
        unsaved.isRecording = { [weak systemTranscription] in systemTranscription?.isRunning == true }
        // The follow-up field turns off while a speaker's name is typed, and it observes only this
        // controller.
        readerChange = reader.objectWillChange.sink { [weak self] in self?.objectWillChange.send() }
        sessionChange = history.$detail
            .map { $0?.sessionID }
            .removeDuplicates()
            .sink { [weak self] session in self?.reader.open(session) }
        linkChange = history.$detail
            .sink { [transcriptChats] entry in
                if let entry, entry.isTranscript { transcriptChats.take(entry.transcriptChat, on: entry.id) }
            }
        namedChatChange = chats.$followed
            .sink { [weak self] chats in
                self?.linkNamed(chats)
                self?.followHistory(of: chats)
                self?.takeBackQuestion(in: chats)
            }
        // Each source fires before its change lands, so this waits a turn to read it.
        tabsChange = Publishers.Merge4(
            promptRun.$result.map { _ in }, chats.$followed.map { _ in }, endedSessions.objectWillChange,
            transcriptChats.objectWillChange
        )
        .receive(on: DispatchQueue.main)
        .sink { [weak self] in self?.updateTabs() }
        noteChange = promptRun.$result
            .compactMap { run in
                if let run, case .replied = run.state { run.input.id } else { nil }
            }
            .receive(on: DispatchQueue.main)
            .sink { [endedSessions] entry in endedSessions.session(for: entry)?.settleFailedNote() }
        entriesChange = history.$results
            .sink { [weak self] results in self?.model.replace(history: results?.byDay) }
        // A page whose entry is gone closes. The hop lets the page and the history settle first,
        // since each follows the other.
        openedEntryChange = history.$openedID
            .filter { $0 == nil }
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                guard let self, self.history.openedID == nil else { return }
                switch model.page {
                case .entry: keepingTyped { model.show(.commands) }
                case .chat where chatEntry != nil: leaveDeletedChat()
                default: break
                }
            }
        // The model owns what the list is narrowed to. History only follows.
        filterChange =
            $model
            .filter(\.searchesHistory)
            .sink { [weak self] model in self?.history.filter(query: model.query, section: model.historySection) }
        commandSearchChange =
            $model
            .map(\.commandSearch.searchesCommandsOnly)
            .removeDuplicates()
            .sink { [weak self] isSearching in
                if isSearching, self?.model.skillLoad == .failed { self?.loadSkills() }
            }
        unsavedSearchChange =
            $model
            .map { $0.searchesHistory ? $0.needle : "" }
            .removeDuplicates()
            .sink { [weak self] text in self?.unsaved.search(text) }
    }

    func track(_ settings: DaemonSettings) {
        self.settings = settings
        promptsChange = settings.$snapshot
            .compactMap { $0?.prompts.entries }
            .removeDuplicates()
            .sink { [weak self] entries in
                guard let self else { return }
                enabledPrompts = entries.filter(\.enabled)
                model.canAddPrompt = entries.count < PromptEdits.maximumPrompts
                model.replace(prompts: enabledPrompts)
                followDraft(in: entries)
            }
        chordChange = settings.$snapshot
            .map { $0?.promptListShortcut.storedChord }
            .sink { [weak self] chord in
                Task { @MainActor in self?.chord.bind(chord) }
            }
        statsOfferChange = settings.$snapshot
            .map { [weak settings] _ in settings?.offersStats ?? false }
            .removeDuplicates()
            .sink { [weak self] offersStats in self?.model.replace(offersStats: offersStats) }
        historySettingChange = settings.$snapshot
            .compactMap { [weak settings] _ in settings?.confirmed?.historyEnabled }
            .removeDuplicates()
            .sink { [weak self] keepsHistory in
                guard let self else { return }
                model.keepsHistory = keepsHistory
                chats.keepsHistory = keepsHistory
                guard panel.isVisible else { return }
                if keepsHistory {
                    history.open(query: model.searchesHistory ? model.query : "", section: model.historySection)
                } else {
                    history.close()
                }
            }
        assistantChange = settings.$assistantName
            .removeDuplicates()
            .sink { [weak self] name in
                guard let self else { return }
                unsearchedChat = nil
                model.assistantName = name
                if panel.isVisible { loadSkills() }
            }
        modelChange = settings.$snapshot
            .compactMap { [weak settings] _ in settings?.confirmed.map(ModelCatalog.Selection.init) }
            .removeDuplicates()
            .sink { [weak self] selection in
                guard let self, model.listing == .models else { return }
                model.updateModels(selection)
            }
    }

    private func followSettings() {
        model.replace(settings: allSettings.list)
        // The hop lets the change land, since each source tells before it.
        settingsChange = allSettings.objectWillChange
            .receive(on: DispatchQueue.main)
            .sink { [weak self] in
                guard let self else { return }
                // Another page can cover the list and then give it back.
                guard model.usesSettings else { return }
                objectWillChange.send()
                model.replace(settings: allSettings.list)
            }
    }

    /// The app scene owns the poller and phone pairing, so they arrive after init.
    func track(_ poller: StatusPoller, phonePairing: PhonePairing) {
        self.phonePairing = phonePairing
        self.poller = poller
        setupChange = Publishers.CombineLatest3(setup.$items, settingsHealth.$status, poller.$failure)
            .map { SetupItem.all(inspected: $0, settingsStatus: $1, startFailure: $2).count }
            .removeDuplicates()
            .sink { [weak self] steps in self?.model.replace(setupSteps: steps) }
    }

    func press() {
        switch gesture.press(isOpen: panel.isVisible, isBusy: { prompts.isBusy($0) }) {
        case .ignore: break
        case .open:
            open()
            openedByShortcut()
        case .close:
            if model.requestClose() { close() }
        }
    }

    func selectLine(_ line: SystemTranscript.Line.ID, extending: Bool) {
        model.lineSelection.select(line, extending: extending, in: systemTranscription.transcript.lineIDs)
    }

    /// `nil` shows the pane Settings last showed.
    func showSettings(_ destination: SettingsPaneRequest.Destination?) {
        closeForWindow()
        if let item = announcements.unread, destination == .row(item.destination) {
            announcements.dismiss(item)
        }
        openSettings(destination)
    }

    func openSettingsFile() {
        closeForWindow()
        Task { await settingsHealth.openSettingsFile { openSettings(nil) } }
    }

    func run(_ command: PaletteCommand) {
        // A click can run a row the keys left, and what opens goes back to it.
        model.select(command.id)
        switch command.action {
        case .showLiveTranscript:
            model.show(.liveTranscript)
        case .startTranscription:
            startTranscription()
        case .startDictation:
            close()
            dictation.afterRecording { Task { await DictationClient.dictateToHistory() } }
        case .startAsk:
            // Closes first, as the Ask shortcut does, so the question starts a chat and the
            // palette opens on it over the app in front.
            close()
            dictation.afterRecording { [ask] in ask.press() }
        case .startChat(let question, let guide):
            startChat(question, context: guide.map(ChatContext.guide))
        case .useGuide(let guide):
            model.use(guide)
        case .showHistory(let section):
            model.listHistory(section)
        case .clearHistory:
            model.isConfirmingClear = true
        case .newPrompt:
            model.open(PromptDraft())
            rereadDraft()
        case .runPrompt(let id) where model.input != nil:
            if let input = model.input { runPrompt(id, on: input) }
        case .runOneOff(let instructions):
            guard let input = model.input else { return }
            runPrompt(.oneOff(instructions: instructions), named: instructions, on: input)
        case .runBuiltInNote:
            if let input = model.input { runPrompt(.builtInNote, named: command.title, on: input) }
        case .runPrompt(let id):
            close()
            gesture.chose(id)
            dictation.afterRecording { [prompts, frontApp] in prompts.press(id, in: frontApp?.bundleIdentifier) }
        case .openSettings(let destination):
            showSettings(destination)
        case .openSetup:
            closeForWindow()
            openSetup()
        case .showPhonePairing:
            model.show(.phonePairing)
        case .showStats:
            model.show(.stats)
        case .openSettingsFile:
            openSettingsFile()
        case .listOptions(let id):
            followSettings()
            model.listOptions(of: id)
        case .changeSetting(let edit, _):
            // The setting may have changed since the row was drawn.
            model.replace(settings: allSettings.list)
            guard model.items.contains(.command(command)) else { return }
            if !command.isChosen, let asked = allSettings.apply(edit) {
                model.askedSetting = asked
                return
            }
            if model.listing != .settings { finishPick() }
        case .listModels:
            model.listModels(selection: settings?.confirmed.map(ModelCatalog.Selection.init))
        case .chooseModel(let choice):
            guard !isSavingModel else { return }
            if choice.isChosen {
                finishPick()
            } else if choice.patch.changesModelServer(of: settings?.confirmed) {
                changingServer = choice
            } else {
                saveModel(choice)
            }
        case .addWord(let word):
            editDictionary { try await VocabularyClient.add(word) }
        case .listDictionary:
            model.listDictionary()
            readDictionary()
        case .listedWord:
            // ⌘⌫ removes it, so a click only selects it.
            break
        }
    }

    private func listSettings() {
        followSettings()
        model.listSettings()
        Task { await allSettings.refresh() }
    }

    var settingFailure: String? { allSettings.failure ?? allSettings.notices.first(where: \.isProblem)?.message }

    /// A restart has a button of its own.
    var settingNotice: String? { allSettings.notices.first { !$0.isProblem && $0 != .restartNeeded }?.message }

    private func finishPick() {
        if model.isInSettings { model.leaveList() } else { close() }
    }

    func loadModels(from visit: PaletteModel.Visit) async {
        do {
            try await ChatClient.listModelCatalog { [weak self] group in
                guard !Task.isCancelled else { return }
                self?.model.receive(group, from: visit)
            }
            model.finishModels(from: visit)
        } catch {
            guard !Task.isCancelled else { return }
            log.error("Model catalog failed: \(String(describing: error), privacy: .private)")
            model.finishModels(
                from: visit, failure: "Couldn’t load all models. Open Assistant settings to try again.")
        }
    }

    func saveModel(_ choice: ModelChoice, changeServer: Bool = false) {
        guard let visit = model.catalogVisit, !isSavingModel else { return }
        model.modelSaveFailure = nil
        isSavingModel = true
        Task {
            defer { isSavingModel = false }
            let saved = await settings?.setDefaultModel(choice, changeServer: changeServer)
            guard model.catalogVisit == visit, panel.isVisible else { return }
            if saved == true {
                finishPick()
            } else {
                model.modelSaveFailure = .init()
            }
        }
    }

    func choose(_ item: PaletteItem) {
        switch item {
        case .command(let command):
            run(command)
        case .entry(let entry) where model.isLive(entry):
            model.show(.liveTranscript)
        case .entry(let entry):
            openEntry(entry.id)
        case .unsaved(let transcript):
            unsaved.clearError()
            model.show(.unsaved(transcript))
        case .session(let session):
            resolve(session)
        case .missingTranscripts:
            unsaved.clearError()
            model.listMissingTranscripts()
        case .chat(let chat):
            chats.open(chat.key, folder: chat.newest.project)
            showChat()
        case .result(let result):
            guard let entry = model.threadEntry else { return }
            history.forgetCopied()
            if entry.isTranscript { return openEntry(entry.id, on: .result(result.id)) }
            promptRun.show(saved: result, on: entry)
            model.show(.result)
        }
    }

    private func openEntry(_ id: UInt64, on tab: TranscriptTabs.Tab? = nil) {
        guard !history.isClearing else { return }
        history.openEntry(id)
        model.open(entry: id, on: tab)
        updateTabs()
        loadThread()
    }

    func openEntry(of ask: ChatAsk) {
        guard let id = ask.entryID else { return }
        openEntry(id)
    }

    func show(entry: UInt64) {
        open()
        if model.returnsToChat {
            chats.close()
            model.leaveChat()
        }
        openEntry(entry)
    }

    var askTarget: AskTarget? {
        model.askTarget(shown: chats.shown)
    }

    func openReplying(quoting entry: UInt64) {
        guard chats.open(quoting: entry) else { return }
        showChat()
    }

    /// Opens on the chat `Chats.shown` holds.
    func showChat() {
        open()
        showChatPage()
    }

    private func showChatPage() {
        if model.page == .result { promptRun.cancel() }
        // Text typed on another tab of the same transcript moves to the chat.
        let typed = model.page == .entry && model.transcript?.entry == chatEntry ? model.followUp : ""
        model.openChat()
        model.followUp = typed
        followChat()
    }

    /// `nil` except on a transcript's page and its chat's.
    var tabs: TranscriptTabs? {
        guard let transcript = model.transcript else { return nil }
        let isShown =
            switch model.page {
            case .entry: history.detail.map { $0.isTranscript && $0.status != .deletionPending } ?? false
            case .chat: chatEntry == transcript.entry
            default: false
            }
        return isShown ? transcript.tabs : nil
    }

    private var chatEntry: UInt64? {
        chats.shown.flatMap { chat in
            unlinkedChats[chat.id] ?? chat.transcript ?? chat.key.flatMap(transcriptChats.entry(of:))
        }
    }

    var transcriptTime: String {
        guard let created = history.detail?.created else { return "" }
        return "\(HistoryDay.title(for: created)), \(HistoryDay.time(of: created))"
    }

    var transcriptTitle: String { history.detail?.heading ?? "Transcript" }

    func choose(_ tab: TranscriptTabs.Tab) {
        guard let transcript = model.transcript, tab != transcript.tabs.current else { return }
        history.forgetCopied()
        guard tab != .chat else { return openChat(about: transcript.entry) }
        let leavesChat = model.page == .chat
        if leavesChat, history.openedID != transcript.entry { history.openEntry(transcript.entry) }
        model.show(tab: tab)
        if leavesChat {
            chats.close()
            updateTabs()
        }
    }

    private func openChat(about entry: UInt64) {
        if let chat = transcriptChats.chat(on: entry) {
            chats.open(chat, folder: nil)
        } else if !chats.open(quoting: entry) {
            return
        }
        showChatPage()
    }

    private func followChat() {
        guard model.page == .chat else { return }
        guard let entry = chatEntry else { return history.closeEntry() }
        if history.openedID != entry { history.openEntry(entry) }
        model.showChatTab(of: entry)
        updateTabs()
        loadThread()
    }

    /// A deletion elsewhere has to reach whatever shows the words. `nil` stands for any session.
    func transcriptChanged(of sessionID: String?) {
        reader.transcriptChanged(of: sessionID)
        if model.page == .liveTranscript, !systemTranscription.isRunning, let last = endedSessions.last,
            sessionID == last.id, let entry = last.entryID
        {
            let losesWords = last.losesWords()
            let visit = model.visit
            Task {
                guard await losesWords.value, model.visit == visit, !systemTranscription.isRunning,
                    endedSessions.last === last
                else { return }
                openEntry(entry)
            }
        }
        followShownChat()
        guard let id = history.openedID, history.deletingID != id,
            sessionID == nil || history.detail == nil || history.detail?.sessionID == sessionID
        else { return history.transcriptChanged() }
        // Reads only the entry. A refresh could drop its row from a search it no longer matches.
        history.openEntry(id)
        reloadThread()
        if sessionID == nil { history.transcriptChanged() }
    }

    private func followShownChat() {
        guard let key = chats.shown?.key else { return }
        Task {
            switch await chats.fateOfShown() {
            case .kept: break
            case .renamed(let renamed):
                chats.renamed(key, to: renamed)
                transcriptChats.renamed(key, to: renamed)
            case .deleted: leaveDeletedChat()
            }
        }
    }

    /// Lets the person keep a question they were typing when its page had to close.
    private func keepingTyped(_ leave: () -> Void) {
        let typed = model.followUp
        leave()
        if typed.contains(where: { !$0.isWhitespace }) { model.query = typed }
    }

    private func leaveDeletedChat() {
        guard let chat = chats.shown else { return }
        keepingTyped {
            chats.close()
            model.leaveChat()
        }
        guard let key = chat.key else { return }
        chats.deleted(key)
        transcriptChats.deleted(key)
    }

    /// A chat whose question was refused for its text is gone, and one with a saved question can be
    /// deleted from outside.
    private func followHistory(of chats: [Chat]) {
        for chat in chats {
            guard let key = chat.key, let entry = transcriptChats.entry(of: key) else { continue }
            if chat.asks.contains(where: \.hasLostQuote) {
                unlinkedChats[chat.id] = entry
                transcriptChats.deleted(key)
            } else if chat.asks.contains(where: { $0.entryID != nil }) {
                transcriptChats.saved(key)
            }
        }
    }

    private func linkNamed(_ chats: [Chat]) {
        for (id, entry) in unlinkedChats {
            guard let chat = chats.first(where: { $0.id == id }) else {
                unlinkedChats[id] = nil
                continue
            }
            guard let key = chat.key, !chat.asks.contains(where: \.hasLostQuote) else { continue }
            unlinkedChats[id] = nil
            transcriptChats.begin(key, on: entry)
        }
    }

    /// Gives the typed question back when the daemon refused the text it was about, so the next one
    /// starts a new chat on the text that is left.
    private func takeBackQuestion(in chats: [Chat]) {
        guard let (id, entry) = quoting else { return }
        let chat = chats.first { $0.id == id }
        if let ask = chat?.asks.first, ask.isRunning { return }
        quoting = nil
        guard let chat, let ask = chat.asks.first, ask.hasLostQuote else { return }
        unlinkedChats[id] = entry
        if let key = chat.key { transcriptChats.deleted(key) }
        guard model.page == .chat, self.chats.shown?.id == id, model.followUp.isEmpty else { return }
        model.followUp = ask.question
    }

    private func updateTabs() {
        guard var transcript = model.transcript else { return }
        let entry = transcript.entry
        let hasChat =
            transcriptChats.chat(on: entry) != nil || chats.replying(quoting: entry) != nil
            || model.page == .chat && chatEntry == entry
        let readsResults = transcript.follow(note: unsavedNote(on: entry)?.title, hasChat: hasChat)
        // Every write publishes the model, and a chat reports each step.
        if transcript != model.transcript { model.transcript = transcript }
        guard readsResults else { return }
        model.requestThread(of: entry, opens: model.isThreadOpen(of: entry))
        loadThread()
    }

    /// A note that ended still reads as being written until its result is read.
    var note: TranscriptNote? {
        guard let transcript = model.transcript else { return nil }
        return unsavedNote(on: transcript.entry)
            ?? transcript.tabs.note.map { TranscriptNote(title: $0, state: .writing) }
    }

    /// A prompt run from the palette comes before the call's note.
    private func unsavedNote(on entry: UInt64) -> TranscriptNote? {
        if let run = promptRun.result, run.input.id == entry {
            switch run.state {
            case .running: return TranscriptNote(title: run.promptName, state: .writing)
            case .failed(let failure): return TranscriptNote(title: run.promptName, state: .failed(failure))
            case .replied: break
            }
        }
        return endedSessions.session(for: entry)?.note
    }

    func cancelNote() {
        guard let entry = model.transcript?.entry else { return }
        if isRunningPrompt(on: entry) {
            promptRun.cancel()
            updateTabs()
        } else {
            endedSessions.session(for: entry)?.cancelNote()
        }
    }

    private func isRunningPrompt(on entry: UInt64) -> Bool {
        promptRun.result.map { $0.input.id == entry && $0.isRunning } ?? false
    }

    func retryNote() {
        guard let entry = model.transcript?.entry else { return }
        if let run = promptRun.result, run.input.id == entry, case .failed = run.state {
            promptRun.retry()
        } else {
            endedSessions.session(for: entry)?.retryNote()
        }
    }

    var askField: PaletteActions.AskField? { decisions.askField }

    var inputButton: PaletteActions.InputButton? { decisions.inputButton }

    func toggleDictation() {
        dictation.toggle { [weak self] text in
            guard let self else { return }
            if model.page == .chat {
                model.followUp = text
            } else {
                model.query = text
            }
        }
    }

    func sendFollowUp() {
        guard chats.send(model.followUp) else { return }
        model.followUp = ""
        // Back to resting, so the selection follows the reply to this follow-up.
        model.messageSelection = MessageSelection()
    }

    func returnOnFollowUp() {
        switch decisions.followUpReturn {
        case .dictation?:
            toggleDictation()
        case .send?:
            sendFollowUp()
        case .followUp?:
            guard let entry = model.transcript?.entry else { return }
            openChat(about: entry)
            sendFollowUp()
        case .start(let quote, let entry)?:
            startChat(model.followUp, context: .quote(text: quote, entry: entry))
        case .type(let text)?:
            deliver(text)
        case nil:
            break
        }
    }

    private func startChat(_ question: String, context: ChatContext?, checkingHistory: Bool = false) {
        guard starting == nil else { return }
        let confirmed = settings?.confirmed
        starting = Task {
            defer { if !Task.isCancelled { starting = nil } }
            guard !Task.isCancelled else { return }
            if checkingHistory {
                if let settings, confirmed == nil { await settings.sync() }
                let searched =
                    if model.keepsHistory || confirmed?.historyEnabled == true {
                        await history.waitForSearch(matching: question)
                    } else {
                        settings?.confirmed?.historyEnabled == false
                    }
                guard !Task.isCancelled, let command = model.selected?.command,
                    command.action == .startChat(question), model.selectedIndex == 0
                else { return }
                guard searched else {
                    unsearchedChat = command
                    return
                }
            }
            let assistant = (confirmed ?? settings?.confirmed).flatMap { $0.hasAssistantID ? $0.assistantID : nil }
            await chats.startNew(question, context: context, expectedAssistant: assistant)
            guard !Task.isCancelled else { return }
            if model.page == .commands { model.finishChatDraft() }
            if tabs != nil, let entry = context?.source?.entry, let chat = chats.shown {
                unlinkedChats[chat.id] = entry
                quoting = (chat.id, entry)
                linkNamed(chats.followed)
            }
            model.followUp = ""
            showChatPage()
            takeBackQuestion(in: chats.followed)
        }
    }

    var canReturnOnFollowUp: Bool {
        switch decisions.followUpReturn {
        case .dictation?: dictation.phase.canToggle
        case .send?: chats.canSend(model.followUp)
        case .followUp?: true
        case .start?: starting == nil
        case .type?: !history.isClearing
        case nil: false
        }
    }

    func delete(_ entry: HistoryItem) {
        history.delete(entry.id) { [weak self] failure in
            guard let self, entry.isTranscript else { return }
            if failure == nil, let chat = transcriptChats.chat(on: entry.id) { transcriptChats.deleted(chat) }
            // The entry's session is deleted too, and the list may still show it.
            unsaved.spawnRefresh()
        }
    }

    func deleteChat(_ chat: ChatKey) {
        history.deleteChat(chat) { [weak self] in
            self?.chats.deleted(chat)
            self?.transcriptChats.deleted(chat)
        }
        guard chats.shown?.key == chat else { return }
        chats.close()
        model.leaveChat()
    }

    func delete(_ session: SavedSession) {
        Task { await unsaved.delete(session) }
    }

    private func resolve(_ session: SavedSession) {
        guard canResolve(session) else { return }
        Task {
            switch session.state {
            case .interrupted: await unsaved.finish(session)
            case .missing: await unsaved.restore(session)
            case .passFailed: await unsaved.retryFinalPass(session)
            case .finishing: break
            }
        }
    }

    /// The daemon finishes one session at a time, and none while one records.
    private func canResolve(_ session: SavedSession) -> Bool {
        !unsaved.isChanging
            && (session.state != .interrupted || !systemTranscription.isRunning && !unsaved.isFinishing)
    }

    /// Return: saved text is typed into the app in front, as in a clipboard
    /// history. Anything else, or with no app to type into, is chosen.
    func chooseSelected(isKeyHeld: Bool = false) {
        // A held Return would flip a setting back and forth.
        if isKeyHeld, model.isInSettings { return }
        if dictation.phase.takesKeys { return toggleDictation() }
        guard let item = model.selected else { return }
        if case .startChat(let question, nil) = item.command?.action, model.selectedIndex == 0, model.searchesHistory {
            startChat(question, context: nil, checkingHistory: true)
            return
        }
        guard decisions.typesOnReturn(item) else { return choose(item) }
        switch item {
        case .result(let result):
            deliver(result.text)
        case .entry, .chat:
            // A row holds only the start of its text.
            guard typing == nil, let entry = item.historyItem else { return }
            typing = Task {
                defer { typing = nil }
                guard let text = await history.typingText(of: entry.id), !Task.isCancelled else { return }
                deliver(text)
            }
        case .command, .unsaved, .session, .missingTranscripts:
            break
        }
    }

    var canChooseSelected: Bool {
        if dictation.phase.takesKeys { return dictation.phase.canToggle }
        return switch model.selected {
        case .session(let session): canResolve(session)
        case .command(let command) where command.action == .startTranscription:
            !isStartingChat && !systemTranscription.isStarting
        default: !isStartingChat
        }
    }

    var returnTitle: String? { decisions.returnTitle(typingInto: frontApp?.localizedName) }

    var tabChoosesSelected: Bool { decisions.tabChoosesSelected }

    /// Opens the selected entry's thread. Returns whether there was one to open.
    func expandThread() -> Bool {
        guard let entry = model.threadEntry, !model.isThreadOpen(of: entry.id) else { return false }
        toggleThread(of: entry)
        return true
    }

    func toggleThread(of entry: HistoryItem) {
        guard !model.isThreadOpen(of: entry.id) else {
            model.foldThread()
            return
        }
        model.requestThread(of: entry.id, opens: true)
        loadThread()
    }

    private func reloadThread() {
        guard let thread = model.thread else { return }
        model.requestThread(of: thread.entryID, opens: thread.isOpen)
        loadThread()
    }

    /// Reads what the model asked for. The model drops a read that a later
    /// request overtook.
    private func loadThread() {
        guard let entry = model.threadRequest?.entryID else { return }
        // An older read could lack the result this one is for.
        readingThread?.cancel()
        readingThread = Task {
            let results = await history.thread(of: entry)
            guard !Task.isCancelled else { return }
            model.replace(results: results, of: entry)
        }
    }

    func saveTitle() {
        guard let renaming = model.renaming else { return }
        let title = model.renamingTitle
        let isEdited = model.isTitleEdited
        model.stopRenaming()
        // A field left as it was must not undo a title that Aria gave meanwhile.
        guard isEdited else { return }
        switch renaming {
        case .entry(let id):
            history.rename(id, to: title)
        case .chat(let key):
            history.renameChat(key, to: title) { [weak self] renamed in
                self?.chats.renamed(key, to: renamed)
                self?.transcriptChats.renamed(key, to: renamed)
            }
        }
    }

    /// What can be done on the page or with its selected row, built at each
    /// key press so it acts on what is selected then.
    var actions: [PaletteAction] {
        decisions.all
    }

    /// Whether the ⌘K list holds more than the footer shows.
    var hasMenu: Bool {
        actions.contains { !$0.isInFooter }
    }

    private var decisions: PaletteActions {
        let tabs = tabs
        let entry = tabs == nil ? nil : model.transcript?.entry
        let linkedChat = entry.flatMap(transcriptChats.chat(on:))
        let replyingAbout = linkedChat.flatMap(chats.replying) ?? entry.flatMap(chats.replying(quoting:))
        return PaletteActions(
            model: model, result: promptRun.result, isSystemTranscriptionRunning: systemTranscription.isRunning,
            isStopping: systemTranscription.isFinishing,
            transcript: systemTranscription.transcript, detail: history.detail,
            isLoadingDetail: history.isLoadingDetail, chat: chats.shown, chatTakesFollowUp: chats.takesFollowUp,
            replying: selectedReplying, history: history.work, hasFrontApp: frontApp != nil,
            phonePairingStatus: phonePairing?.status ?? .loading,
            canSwitchPhonePairing: phonePairing?.canSwitch ?? false, stats: stats.phase,
            isEditingDictionary: dictionaryEdit != nil,
            isChangingUnsaved: unsaved.isChanging, dictation: dictation.phase,
            needsRestart: allSettings.notices.contains(.restartNeeded),
            canRestart: poller.map { $0.state != .working } ?? false, tabs: tabs, linkedChat: linkedChat,
            isLinkedChatReplying: replyingAbout != nil)
    }

    private var selectedReplying: Chat? {
        switch model.selected {
        case .entry(let entry): chats.replying(quoting: entry.id)
        case .chat(let chat): chats.replying(chat.key)
        default: nil
        }
    }

    func perform(_ action: PaletteAction) {
        switch action.kind {
        case .addWord(let word): editDictionary { try await VocabularyClient.add(word) }
        case .removeWord(let word): editDictionary { try await VocabularyClient.remove(word) }
        case .copyEntry(let entry): history.copy(entry.id)
        case .copyDetail:
            if let result = focusedResult {
                history.copy(text: result.text)
            } else if tabs != nil, let transcript = reader.lines(over: history.detail?.text ?? "") {
                history.copy(text: transcript.text())
            } else {
                history.copy()
            }
        case .copyText(let text), .copyCode(let text): history.copy(text: text)
        case .copyTranscript: history.copy(text: systemTranscription.transcript.text)
        case .runPrompt(let entry): listPrompts(for: entry)
        case .useInChat(let guide): model.use(guide)
        case .listSettings: listSettings()
        case .transcribeAgain: history.regenerate()
        case .rename(let entry): model.startRenaming(entry)
        case .renameChat(let key): model.startRenaming(key)
        case .delete(let entry): deletion = entry
        case .open(let item): choose(item)
        case .editPrompt(let id): editPrompt(id)
        case .saveAsPrompt(let instructions):
            model.open(PromptDraft(instructions: instructions, kind: .compose), replacing: true)
        case .retry: promptRun.retry()
        case .stop: stopTranscription()
        case .typeText(let text): deliver(text)
        case .stopAsk(let key): chats.stop(key)
        case .deleteChat(let chat): chatDeletion = chat
        case .copyPairingCode(let invite, let expiresAt): phonePairing?.copy(invite, until: expiresAt)
        case .turnOnPhonePairing:
            showSettings(.pane(.phone))
            _ = allSettings.apply(.phonePairing(true))
        case .turnOffPhonePairing: _ = allSettings.apply(.phonePairing(false))
        case .turnOnStats: _ = allSettings.apply(.daemon(\.statsEnabled, true))
        case .reloadStats: stats.reload()
        case .openSettings(let destination): showSettings(destination)
        case .restartToApply:
            Task { [poller] in await poller?.restartToApply() }
        case .showInFinder(let file):
            close(returningFocus: false)
            NSWorkspace.shared.activateFileViewerSelecting([file])
        case .saveTranscript: saveShownTranscript(returningTo: .previousSearch)
        case .discardTranscript: model.transcriptConfirmation = .previousSearch
        case .restoreAllSessions: Task { await unsaved.restoreAll() }
        case .deleteSession(let session): sessionDeletion = session
        case .restoreSession(let session): resolve(session)
        case .openEntry(let entry): openEntry(entry)
        }
    }

    /// Asks first while Aria still improves the text, since saving ends that.
    func saveShownTranscript(returningTo destination: PaletteModel.TranscriptDestination) {
        guard case .unsaved(let transcript) = model.page else { return }
        let visit = model.visit
        Task {
            let isImproving = await unsaved.isImproving(transcript)
            guard model.visit == visit else { return }
            if isImproving { model.earlySave = destination } else { chooseFile(returningTo: destination) }
        }
    }

    func chooseFile(whenReady: Bool = false, returningTo destination: PaletteModel.TranscriptDestination) {
        guard case .unsaved(let transcript) = model.page else { return }
        let visit = model.visit
        Task {
            let savePanel = NSSavePanel()
            savePanel.nameFieldStringValue = transcript.path.lastPathComponent
            savePanel.allowedContentTypes = [.plainText]
            savePanel.canCreateDirectories = true
            guard let file = await panel.choose(savePanel), model.visit == visit else { return }
            finishTranscript(whenReady ? .saveWhenReady(file) : .save(file), returningTo: destination)
        }
    }

    enum TranscriptAction {
        case save(URL)
        case saveWhenReady(URL)
        case discard
    }

    func finishTranscript(_ action: TranscriptAction, returningTo destination: PaletteModel.TranscriptDestination) {
        guard case .unsaved(let transcript) = model.page, transcriptExit == nil else { return }
        if case .saveWhenReady(let file) = action {
            unsaved.saveWhenReady(transcript, to: file)
            // It stays in the list, so the page has to leave by itself.
            return model.leaveUnsaved(to: destination)
        }
        transcriptExit = (model.visit, destination)
        Task {
            defer { transcriptExit = nil }
            switch action {
            case .save(let file): await unsaved.save(transcript, to: file)
            case .discard: await unsaved.discard(transcript)
            case .saveWhenReady: break
            }
        }
    }

    func toggleMenu() {
        model.toggleMenu(count: hasMenu ? actions.count : 0)
    }

    func runMenuAction(at index: Int) {
        let actions = actions
        model.closeMenu()
        guard actions.indices.contains(index), actions[index].isEnabled else { return }
        perform(actions[index])
    }

    /// Every pointer move calls this, and each write to the model redraws the palette.
    private func followPointer(_ follows: Bool) {
        if model.followsPointer != follows { model.followsPointer = follows }
    }

    /// Give the current page first chance at the app's Settings shortcut.
    func takesMenuKey(_ event: NSEvent?) -> Bool { event.map(panel.takesMenuKey) ?? false }

    func press(_ event: NSEvent) -> Bool {
        if PanelKey.returnToSearch.matches(event) {
            if !event.isARepeat { returnToSearch() }
            return true
        }
        if let index = model.menuIndex {
            return pressMenu(event, at: index)
        }
        // Held down, the Return that stopped a recording would go on to send its words.
        if event.isARepeat, model.page != .prompt, PanelKey.submits(event) { return true }
        if PanelKey.escape.matches(event) {
            escape()
            return true
        }
        if PanelKey.copy.matches(event), panel.hasSelection { return false }
        if model.page == .prompt, PanelKey.save.matches(event) {
            saveDraft()
            return true
        }
        // The field for the speaker's name takes the keys.
        if reader.naming != nil { return false }
        // While a name is edited, the keys go to its field.
        if model.page == .chat, !model.isRenaming {
            let asks = chats.shown?.asks ?? []
            if let step = Self.step(for: event) ?? Self.arrowStep(for: event) {
                model.messageSelection.move(by: step, extending: false, in: asks)
                return true
            }
            if let step = Self.extendStep(for: event) {
                model.messageSelection.move(by: step, extending: true, in: asks)
                return true
            }
            // With a follow-up typed, ⌘A selects its text instead.
            if PanelKey.selectAll.matches(event), model.followUp.isEmpty {
                model.messageSelection.selectAll(in: asks)
                return true
            }
        }
        if model.page == .liveTranscript {
            let lines = systemTranscription.transcript.lineIDs
            if let step = Self.step(for: event) ?? Self.arrowStep(for: event) {
                model.lineSelection.markNewestOrMove(by: step, extending: false, in: lines)
                return true
            }
            if let step = Self.extendStep(for: event) {
                model.lineSelection.markNewestOrMove(by: step, extending: true, in: lines)
                return true
            }
        }
        // As in Messages: with a follow-up typed, ⌘⌫ deletes it rather than the chat or the entry.
        if PanelKey.delete.matches(event), !model.followUp.isEmpty { return false }
        // Return works on these pages wherever focus is, even in selected text.
        if model.page == .entry || model.page == .result, !model.isRenaming, PanelKey.return.matches(event) {
            if canReturnOnFollowUp { returnOnFollowUp() }
            return true
        }
        if model.page == .entry, tabs == nil, let entry = history.detail?.id,
            let step = Self.step(for: event) ?? Self.arrowStep(for: event)
        {
            // The ends of the thread still take the keys, so they don't beep.
            model.moveDetailFocus(by: step, on: entry)
            return !model.isRenaming
        }
        if let step = Self.step(for: event) {
            guard model.page == .commands else { return false }
            model.moveSelection(by: step)
            return true
        }
        if PanelKey.nextSection.matches(event) || PanelKey.previousSection.matches(event) {
            let step = PanelKey.nextSection.matches(event) ? 1 : -1
            guard let tabs, !model.isRenaming else { return model.cycleSection(by: step) }
            if let tab = tabs.tab(by: step) { choose(tab) }
            return true
        }
        if PanelKey.settings.matches(event), model.opensSettings {
            showSettings(nil)
            return true
        }
        if runNumber(event) { return true }
        if PanelKey.actions.matches(event), hasMenu {
            toggleMenu()
            return true
        }
        if let action = actions.first(where: { $0.key.matches(event) }) {
            // Swallowed, not passed on: a held ⌘⌫ would remove the next listed word once an edit lands.
            if action.isEnabled, !event.isARepeat { perform(action) }
            return true
        }
        guard PanelKey.tab.matches(event), model.page == .commands, !model.isRenaming else { return false }
        // Else a held Tab would go on past the chip it added and move the focus out of the field.
        if event.isARepeat || dictation.phase.takesKeys { return true }
        if tabChoosesSelected {
            chooseSelected()
            return true
        }
        // Passed on, Tab selects what was typed, or leaves the field when Keyboard navigation is on.
        return model.selected == nil || !tabMovesFocus()
    }

    private func pressMenu(_ event: NSEvent, at index: Int) -> Bool {
        let count = actions.count
        if let step = Self.step(for: event) {
            model.moveMenu(by: step, count: count)
            return true
        }
        switch Int(event.keyCode) {
        case kVK_UpArrow: model.moveMenu(by: -1, count: count)
        case kVK_DownArrow: model.moveMenu(by: 1, count: count)
        case kVK_Return, kVK_ANSI_KeypadEnter: runMenuAction(at: index)
        case _ where PanelKey.escape.matches(event) || PanelKey.actions.matches(event): model.closeMenu()
        default:
            model.closeMenu()
            return press(event)
        }
        return true
    }

    /// The result the keys rest on in the entry page. `nil` when they rest on the entry.
    private var focusedResult: PromptResult? {
        history.detail.flatMap { model.focusedResult(on: $0.id) }
    }

    /// A digit runs its prompt by dictation, or on the prompt input. With ⌘, it runs on the
    /// selected entry. Returns whether one ran.
    private func runNumber(_ event: NSEvent) -> Bool {
        guard !model.isRenaming, let number = PanelKey.digit(of: event) else { return false }
        switch event.modifierFlags.intersection(PanelKey.chordModifiers) {
        case .command:
            guard let run = model.prompt(forNumber: number) else { return false }
            runPrompt(run.promptID, on: run.entry)
        case []:
            guard let command = model.command(forNumber: number) else { return false }
            run(command)
        default:
            return false
        }
        return true
    }

    /// ↓ and ↑ with no modifier, where no field takes them.
    private static func arrowStep(for event: NSEvent) -> Int? {
        guard event.modifierFlags.intersection(PanelKey.chordModifiers).isEmpty else { return nil }
        switch Int(event.keyCode) {
        case kVK_DownArrow: return 1
        case kVK_UpArrow: return -1
        default: return nil
        }
    }

    private static func extendStep(for event: NSEvent) -> Int? {
        guard event.modifierFlags.intersection(PanelKey.chordModifiers) == .shift else { return nil }
        switch Int(event.keyCode) {
        case kVK_DownArrow: return 1
        case kVK_UpArrow: return -1
        default: return nil
        }
    }

    private static func step(for event: NSEvent) -> Int? {
        if PanelKey.next.matches(event) { return 1 }
        if PanelKey.previous.matches(event) { return -1 }
        return nil
    }

    func shows(ticket: UInt64) -> Bool {
        promptRun.shows(ticket: ticket) || chats.shows(ticket: ticket)
    }

    var awaitsTicket: Bool { promptRun.awaitsTicket || chats.awaitsTicket }

    /// The palette holds the keys, so it closes before the text is typed. Text
    /// too long to type keeps it open, to say so where the user asked.
    private func deliver(_ text: String) {
        guard ChatClient.fitsDelivery(text) else { return history.refuseTyping() }
        let application = frontApp?.bundleIdentifier
        close()
        Task {
            do {
                delivered(.success(try await ChatClient.deliver(text: text, application: application)))
            } catch {
                log.error("Typing into the app failed: \(String(describing: error), privacy: .private)")
                delivered(.failure(error))
            }
        }
    }

    /// Opens the draft once the daemon has read the file. A failed read says why on the row that
    /// asked.
    func editPrompt(_ id: String) {
        guard let entry = storedPrompt(id), let row = model.selected?.id else { return }
        editing?.cancel()
        editing = Task {
            do {
                let contents = try await readPromptFile(URL(fileURLWithPath: entry.file))
                guard !Task.isCancelled else { return }
                let draft = PromptDraft(editing: entry, contents: contents)
                model.open(draft)
                // A kept draft can use another file.
                if model.draft?.file != draft.file { rereadDraft() }
            } catch {
                log.error("Reading a prompt failed: \(String(describing: error), privacy: .private)")
                guard !Task.isCancelled else { return }
                model.failToEdit(on: row, PromptDraft.Failure(error))
            }
        }
    }

    func keepDraft() {
        model.keepDraft()
        rereadDraft()
    }

    /// A failed read loses nothing, since the daemon refuses a save over text the draft hasn't seen.
    private func rereadDraft(sent: String? = nil) {
        guard let draft = model.draft, let file = draft.file else { return }
        Task {
            do {
                let contents = try await readPromptFile(file)
                guard model.draft?.identity == draft.identity, model.draft?.file == file else { return }
                model.draft?.reread(contents, sent: sent)
            } catch {
                log.error("Reading a draft’s file again failed: \(String(describing: error), privacy: .private)")
            }
        }
    }

    private func followDraft(in entries: [Aria_Daemon_V1_Prompt]) {
        guard let draft = model.draft, let entry = entries.first(where: { $0.id == draft.id }) else { return }
        model.draft?.update(from: entry)
        if model.draft?.file != draft.file { rereadDraft() }
    }

    private func storedPrompt(_ id: String) -> Aria_Daemon_V1_Prompt? {
        settings?.snapshot?.prompts.entries.first { $0.id == id }
    }

    /// Asks over the palette, so choosing doesn't close it. The file goes to
    /// the draft that asked, once the daemon has read it.
    func chooseFile() {
        guard let draft = model.draft?.identity else { return }
        Task {
            guard let file = await panel.choose(PromptFile.openPanel()) else { return }
            do {
                let contents = try await readPromptFile(file)
                guard model.draft?.identity == draft else { return }
                model.draft?.choose(file, contents: contents)
            } catch {
                log.error("Reading a prompt file failed: \(String(describing: error), privacy: .private)")
                guard model.draft?.identity == draft else { return }
                model.draft?.fail(PromptDraft.Failure(error))
            }
        }
    }

    /// The daemon writes the prompt list, and the file when the instructions changed. The list
    /// then arrives with the settings, as any other writer's change does.
    func saveDraft() {
        guard let draft = model.draft, draft.problem == nil, savingDraft == nil else { return }
        let request = draft.saveRequest
        savingDraft = Task {
            defer { savingDraft = nil }
            let outcome = await promptChanges.save(request)
            model.finishSave(of: draft, with: outcome)
            if case .failure = outcome { rereadDraft(sent: draft.instructions) }
        }
    }

    /// Asks the daemon about a transcript first, since a row doesn't say whether its text is final or
    /// its file is there.
    private func listPrompts(for entry: HistoryItem) {
        let isFinishing = model.sessions.contains { $0.entryID == entry.id && $0.isFinishing }
        guard entry.isTranscript, !model.isLive(entry), !isFinishing else { return model.attach(entry, isFinal: false) }
        let visit = model.visit
        Task {
            let read = await history.entry(entry.id)
            let session = read?.sessionID
            let isFinal = if let session { await reader.isFinal(session) } else { read != nil }
            guard model.visit == visit else { return }
            if read?.isTranscriptUnavailable == true { return openEntry(entry.id) }
            model.attach(entry, isFinal: isFinal)
        }
    }

    func runPrompt(_ id: String, on input: HistoryItem) {
        runPrompt(.stored(id: id), named: model.promptName(id) ?? "Prompt", on: input)
    }

    private func runPrompt(_ source: PromptSource, named name: String, on input: HistoryItem) {
        history.forgetCopied()
        endedSessions.session(for: input.id)?.willRun(source)
        promptRun.start(source, named: name, on: input)
        if input.isTranscript { openEntry(input.id, on: .note) } else { model.show(.result) }
    }

    func stopTranscription() {
        Task { await systemTranscription.stop() }
    }

    private func returnToSearch() {
        let leavesChat = model.returnsToChat
        if model.page == .result { promptRun.cancel() }
        model.returnToSearch()
        guard model.page == .commands else { return }
        chats.close()
        if leavesChat, history.isOpen { history.refresh() }
    }

    func escape() {
        if dictation.phase.takesKeys { return dictation.cancel() }
        if !model.isRenaming, reader.cancelNaming() { return }
        // Several messages selected go back to one before the page goes.
        if model.page == .chat, model.messageSelection.collapse(in: chats.shown?.asks ?? []) { return }
        if model.page == .entry, tabs?.current == .note, let entry = model.transcript?.entry, isRunningPrompt(on: entry)
        {
            return cancelNote()
        }
        let leavesChat = model.page == .chat
        if model.page == .result { promptRun.cancel() }
        if model.escape() { close() }
        if model.usesSettings { model.replace(settings: allSettings.list) }
        if !model.returnsToChat { chats.close() }
        followChat()
        // The list shows a chat at its newest ask, which may have come since it was read.
        if leavesChat, model.page == .commands, history.isOpen { history.refresh() }
    }

    private func closeForWindow() {
        NSApplication.shared.activate(ignoringOtherApps: true)
        close(returningFocus: false)
    }

    private func close(returningFocus: Bool = true) {
        cancelPageWork()
        dictation.release()
        promptRun.release()
        model.closeMenu()
        deletion = nil
        chatDeletion = nil
        sessionDeletion = nil
        changingServer = nil
        chats.close()
        loadingSkills?.cancel()
        settingsChange = nil
        panel.hide(returningTo: returningFocus ? frontApp : nil)
        history.close()
        reader.open(nil)
    }

    /// Closing the palette or leaving the page cancels these, so a follow-up asks nothing.
    private func cancelPageWork() {
        dictation.cancel()
        typing?.cancel()
        if let starting {
            starting.cancel()
            self.starting = nil
        }
        if unsearchedChat != nil { unsearchedChat = nil }
        editing?.cancel()
    }

    /// The call pill takes over once the session runs. A failed start leaves the palette open to
    /// say so.
    private func startTranscription() {
        let visit = model.visit
        Task {
            await systemTranscription.start()
            if systemTranscription.isRunning, visit == model.visit, panel.isVisible { close() }
        }
    }

    /// Checks the panel one turn later, since the rows are built just before it shows.
    func sawDeadline(of session: SavedSession) {
        Task {
            guard panel.isVisible else { return }
            unsaved.sawDeadline(of: session)
        }
    }

    func clearHistory() {
        history.clear { [weak self] in self?.unsaved.spawnRefresh() }
    }

    /// Opening a shown palette leaves it as it is, since a reset would lose
    /// what the person was doing.
    func open() {
        guard !panel.isVisible else { return }
        let front = NSWorkspace.shared.frontmostApplication
        frontApp = front?.bundleIdentifier == Bundle.main.bundleIdentifier ? nil : front
        model.reset(prompts: enabledPrompts, isSystemTranscriptionRunning: systemTranscription.isRunning)
        unsaved.clearError()
        // A step may be done or undone outside Aria.
        let setup = setup
        Task { await setup.refresh() }
        if model.keepsHistory { history.open() }
        // A session that ended while the palette was closed may have left a transcript unsaved.
        unsaved.spawnRefresh()
        nameAssistants()
        readDictionary()
        // Read before `/` is typed, so a skill is usually listed by the time its name is.
        loadSkills()
        panel.show(
            PaletteView(
                controller: self, systemTranscription: systemTranscription, setup: setup, history: history,
                unsaved: unsaved))
    }

    /// On every open, since an editor can change the file between opens.
    private func readDictionary() {
        let request = model.beginDictionaryRead()
        Task {
            var readAgain: Bool
            repeat {
                let words = try? await VocabularyClient.words()
                readAgain = model.read(dictionary: words, request: request)
            } while readAgain
        }
    }

    private func loadSkills() {
        loadingSkills?.cancel()
        loadingSkills = Task {
            model.startSkillLoad()
            do {
                let skills = try await listSkills()
                guard !Task.isCancelled else { return }
                model.replace(skills: skills)
            } catch {
                guard !Task.isCancelled else { return }
                log.error("Listing the skills failed: \(String(describing: error), privacy: .private)")
                model.failSkillLoad()
            }
        }
    }

    private func editDictionary(_ change: @escaping @MainActor () async throws -> DictionaryEdit) {
        guard dictionaryEdit == nil else { return }
        let visit = model.visit
        dictionaryEdit = Task {
            defer { dictionaryEdit = nil }
            let notice: PaletteModel.DictionaryNotice
            do {
                let edit = try await change()
                model.record(edit)
                notice = .done(edit)
            } catch {
                log.error("Editing the dictionary failed: \(String(describing: error), privacy: .private)")
                notice = .failed(VocabularyClient.failureMessage(for: error))
            }
            model.note(notice, from: visit)
        }
    }

    /// Until the daemon gives the assistants' names, a chat names its folder.
    private func nameAssistants() {
        guard model.assistantNames.isEmpty, namingAssistants == nil else { return }
        namingAssistants = Task {
            defer { namingAssistants = nil }
            do {
                let assistants = try await ChatClient.assistants()
                model.assistantNames = Dictionary(assistants.map { ($0.id, $0.name) }) { first, _ in first }
            } catch {
                log.error("Naming the assistants failed: \(String(describing: error), privacy: .private)")
            }
        }
    }

    func assistantName(of chat: ChatKey?) -> String? {
        chat.flatMap { model.assistantNames[$0.assistantID] }
    }
}
