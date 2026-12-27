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
    let promptRun: PaletteRun
    /// The entry waiting on its delete to be confirmed.
    @Published var deletion: HistoryItem?
    /// The chat waiting on its delete to be confirmed.
    @Published var chatDeletion: ChatKey?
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
    /// `nil` until the app tracks it.
    private(set) var phonePairing: PhonePairing?
    let allSettings: AllSettings
    /// Shared with the Settings window. The palette refreshes it only while it lists the microphones.
    var microphones: Microphones { allSettings.microphones }
    var listSkills: () async throws -> [ChatGuide] = ChatClient.listChatSkills
    var tabMovesFocus: @MainActor () -> Bool = { NSApplication.shared.isFullKeyboardAccessEnabled }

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
    private var entriesChange: AnyCancellable?
    private var openedEntryChange: AnyCancellable?
    private var filterChange: AnyCancellable?
    private var commandSearchChange: AnyCancellable?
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
    @Published private var starting: Task<Void, Never>?
    var isStartingChat: Bool { starting != nil }
    /// Reads the prompt Edit Prompt opens.
    private var editing: Task<Void, Never>?
    private var namingAssistants: Task<Void, Never>?
    private var loadingSkills: Task<Void, Never>?
    @Published private var dictionaryEdit: Task<Void, Never>?

    init(
        prompts: PromptHotkeys, ask: PressController, systemTranscription: SystemTranscriptionStatus,
        history: HistoryState, chats: Chats, unsaved: UnsavedTranscripts,
        events: DaemonEvents, setup: SetupStatus,
        allSettings: AllSettings, announcements: ReleaseAnnouncements,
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
        self.dictation = dictation
        self.openSettings = openSettings
        self.announcements = announcements
        self.openSetup = openSetup
        self.openedByShortcut = openedByShortcut
        self.setup = setup
        self.allSettings = allSettings
        self.delivered = delivered
        self.readPromptFile = readPromptFile
        self.promptChanges = promptChanges
        promptRun = PaletteRun(
            effects: .init(
                run: { entry, source in try await ChatClient.runPromptForReply(entry: entry, source: source) },
                cancel: { ticket in try await ChatClient.cancel(ticket: ticket) }))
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
            .sink { [weak self] page in
                self?.history.forgetCopied()
                if page != .entry { self?.history.closeEntry() }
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
        entriesChange = history.$results
            .sink { [weak self] results in self?.model.replace(history: results?.byDay) }
        // A page whose entry is gone closes. The hop lets the page and the history settle first,
        // since each follows the other.
        openedEntryChange = history.$openedID
            .filter { $0 == nil }
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                guard let self, self.history.openedID == nil, model.page == .entry else { return }
                model.show(.commands)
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
            history.forgetCopied()
            promptRun.start(.oneOff(instructions: instructions), named: instructions, on: input)
            model.show(.result)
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
        case .chat(let chat):
            chats.open(chat.key, folder: chat.newest.project)
            showChat()
        case .result(let result):
            guard let entry = model.threadEntry else { return }
            history.forgetCopied()
            promptRun.show(saved: result, on: entry)
            model.show(.result)
        }
    }

    private func openEntry(_ id: UInt64) {
        guard !history.isClearing else { return }
        history.openEntry(id)
        model.open(entry: id)
        loadThread()
    }

    func openEntry(of ask: ChatAsk) {
        guard let id = ask.entryID else { return }
        openEntry(id)
    }

    var askTarget: AskTarget? {
        model.askTarget(shown: chats.shown)
    }

    func openReplying(quoting entry: UInt64) {
        guard chats.open(quoting: entry) else { return }
        showChat()
    }

    /// Shows the chat `Chats.shown` holds.
    func showChat() {
        open()
        if model.page == .result { promptRun.cancel() }
        model.openChat()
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
            showChat()
        }
    }

    var canReturnOnFollowUp: Bool {
        switch decisions.followUpReturn {
        case .dictation?: dictation.phase.canToggle
        case .send?: chats.canSend(model.followUp)
        case .start?: starting == nil
        case .type?: !history.isClearing
        case nil: false
        }
    }

    func delete(_ entry: HistoryItem) {
        history.delete(entry.id)
    }

    func deleteChat(_ chat: ChatKey) {
        history.deleteChat(chat) { [weak self] in self?.chats.deleted(chat) }
        guard chats.shown?.key == chat else { return }
        chats.close()
        model.leaveChat()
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
        case .command, .unsaved:
            break
        }
    }

    var canChooseSelected: Bool {
        dictation.phase.takesKeys ? dictation.phase.canToggle : !isStartingChat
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
        Task {
            guard let results = await history.thread(of: entry) else { return }
            model.replace(results: results, of: entry)
        }
    }

    func saveTitle() {
        guard let renaming = model.renaming else { return }
        let title = model.renamingTitle
        model.stopRenaming()
        switch renaming {
        case .entry(let id):
            history.rename(id, to: title)
        case .chat(let key):
            history.renameChat(key, to: title) { [weak self] renamed in
                self?.chats.renamed(key, to: renamed)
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
        PaletteActions(
            model: model, result: promptRun.result, isSystemTranscriptionRunning: systemTranscription.isRunning,
            isStopping: systemTranscription.isStopping,
            transcript: systemTranscription.transcript, detail: history.detail,
            isLoadingDetail: history.isLoadingDetail, chat: chats.shown, chatTakesFollowUp: chats.takesFollowUp,
            replying: selectedReplying, history: history.work, hasFrontApp: frontApp != nil,
            phonePairingStatus: phonePairing?.status ?? .loading,
            canSwitchPhonePairing: phonePairing?.canSwitch ?? false, isEditingDictionary: dictionaryEdit != nil,
            isChangingUnsaved: unsaved.isChanging, dictation: dictation.phase,
            needsRestart: allSettings.notices.contains(.restartNeeded),
            canRestart: poller.map { $0.state != .working } ?? false)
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
            if let result = focusedResult { history.copy(text: result.text) } else { history.copy() }
        case .copyText(let text), .copyCode(let text): history.copy(text: text)
        case .copyTranscript: history.copy(text: systemTranscription.transcript.text)
        case .runPrompt(let entry): model.attach(entry)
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
        case .openSettings(let destination): showSettings(destination)
        case .restartToApply:
            Task { [poller] in await poller?.restartToApply() }
        case .showInFinder(let file):
            close(returningFocus: false)
            NSWorkspace.shared.activateFileViewerSelecting([file])
        case .saveTranscript: saveShownTranscript(returningTo: .previousSearch)
        case .discardTranscript: model.transcriptConfirmation = .previousSearch
        }
    }

    func saveShownTranscript(returningTo destination: PaletteModel.TranscriptDestination) {
        guard case .unsaved(let transcript) = model.page else { return }
        let visit = model.visit
        Task {
            let savePanel = NSSavePanel()
            savePanel.nameFieldStringValue = transcript.path.lastPathComponent
            savePanel.allowedContentTypes = [.plainText]
            savePanel.canCreateDirectories = true
            guard let file = await panel.choose(savePanel), model.visit == visit else { return }
            finishTranscript(.save(file), returningTo: destination)
        }
    }

    enum TranscriptAction {
        case save(URL)
        case discard
    }

    func finishTranscript(_ action: TranscriptAction, returningTo destination: PaletteModel.TranscriptDestination) {
        guard case .unsaved(let transcript) = model.page, transcriptExit == nil else { return }
        transcriptExit = (model.visit, destination)
        Task {
            defer { transcriptExit = nil }
            switch action {
            case .save(let file): await unsaved.save(transcript, to: file)
            case .discard: await unsaved.discard(transcript)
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

    func press(_ event: NSEvent) -> Bool {
        if PaletteKey.returnToSearch.matches(event) {
            if !event.isARepeat { returnToSearch() }
            return true
        }
        if let index = model.menuIndex {
            return pressMenu(event, at: index)
        }
        // Held down, the Return that stopped a recording would go on to send its words.
        if event.isARepeat, model.page != .prompt, PaletteKey.submits(event) { return true }
        if PaletteKey.escape.matches(event) {
            escape()
            return true
        }
        if PaletteKey.copy.matches(event), panel.hasSelection { return false }
        if model.page == .prompt, PaletteKey.save.matches(event) {
            saveDraft()
            return true
        }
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
            if PaletteKey.selectAll.matches(event), model.followUp.isEmpty {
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
        if PaletteKey.delete.matches(event), !model.followUp.isEmpty { return false }
        // Return works on these pages wherever focus is, even in selected text.
        if model.page == .entry || model.page == .result, !model.isRenaming, PaletteKey.return.matches(event) {
            if canReturnOnFollowUp { returnOnFollowUp() }
            return true
        }
        if model.page == .entry, let entry = history.detail?.id,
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
        if PaletteKey.nextSection.matches(event) || PaletteKey.previousSection.matches(event) {
            return model.cycleSection(by: PaletteKey.nextSection.matches(event) ? 1 : -1)
        }
        if PaletteKey.settings.matches(event), model.opensSettings {
            showSettings(nil)
            return true
        }
        if runNumber(event) { return true }
        if PaletteKey.actions.matches(event), hasMenu {
            toggleMenu()
            return true
        }
        if let action = actions.first(where: { $0.key.matches(event) }) {
            // Swallowed, not passed on: a held ⌘⌫ would remove the next listed word once an edit lands.
            if action.isEnabled, !event.isARepeat { perform(action) }
            return true
        }
        guard PaletteKey.tab.matches(event), model.page == .commands, !model.isRenaming else { return false }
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
        case _ where PaletteKey.escape.matches(event) || PaletteKey.actions.matches(event): model.closeMenu()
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
        guard !model.isRenaming, let number = PaletteKey.digit(of: event) else { return false }
        switch event.modifierFlags.intersection(PaletteKey.chordModifiers) {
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
        guard event.modifierFlags.intersection(PaletteKey.chordModifiers).isEmpty else { return nil }
        switch Int(event.keyCode) {
        case kVK_DownArrow: return 1
        case kVK_UpArrow: return -1
        default: return nil
        }
    }

    private static func extendStep(for event: NSEvent) -> Int? {
        guard event.modifierFlags.intersection(PaletteKey.chordModifiers) == .shift else { return nil }
        switch Int(event.keyCode) {
        case kVK_DownArrow: return 1
        case kVK_UpArrow: return -1
        default: return nil
        }
    }

    private static func step(for event: NSEvent) -> Int? {
        if PaletteKey.next.matches(event) { return 1 }
        if PaletteKey.previous.matches(event) { return -1 }
        return nil
    }

    func shows(ticket: UInt64) -> Bool {
        promptRun.shows(ticket: ticket) || chats.shows(ticket: ticket)
    }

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

    func runPrompt(_ id: String, on input: HistoryItem) {
        history.forgetCopied()
        promptRun.start(.stored(id: id), named: model.promptName(id) ?? "Prompt", on: input)
        model.show(.result)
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
        // Several messages selected go back to one before the page goes.
        if model.page == .chat, model.messageSelection.collapse(in: chats.shown?.asks ?? []) { return }
        let leavesChat = model.page == .chat
        if model.page == .result { promptRun.cancel() }
        if model.escape() { close() }
        if model.usesSettings { model.replace(settings: allSettings.list) }
        if !model.returnsToChat { chats.close() }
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
        changingServer = nil
        chats.close()
        loadingSkills?.cancel()
        settingsChange = nil
        panel.hide(returningTo: returningFocus ? frontApp : nil)
        history.close()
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

    private func startTranscription() {
        let visit = model.visit
        Task {
            await systemTranscription.start()
            model.showStartedTranscription(from: visit)
        }
    }

    /// Opening a shown palette leaves it as it is, since a reset would lose
    /// what the person was doing.
    func open() {
        guard !panel.isVisible else { return }
        let front = NSWorkspace.shared.frontmostApplication
        frontApp = front?.bundleIdentifier == Bundle.main.bundleIdentifier ? nil : front
        model.reset(prompts: enabledPrompts, isSystemTranscriptionRunning: systemTranscription.isRunning)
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
