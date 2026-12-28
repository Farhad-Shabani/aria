import AppKit

/// What the palette shows and which row is selected, decided apart from the
/// panel and SwiftUI.
struct PaletteModel: Equatable {
    /// One entry's prompt results, newest first. Its page reads them, and
    /// while open they show as rows under it.
    struct Thread: Equatable {
        let entryID: UInt64
        var results: [PromptResult]
        var isOpen: Bool
    }

    /// The entry whose results are being read, and whether they open as rows.
    struct ThreadRequest: Equatable {
        let entryID: UInt64
        let opens: Bool
    }

    /// What the footer says after a dictionary edit.
    enum DictionaryNotice: Equatable {
        case done(DictionaryEdit)
        case failed(String)

        var message: String {
            switch self {
            case .done(let edit): edit.message
            case .failed(let message): message
            }
        }
    }

    static let numberKeyCount = 9
    static let historyOffNotice = "Aria history is off. Your assistant may keep chats."

    /// The ⌘K list belongs to the page, row and search it opened on.
    private(set) var page = PalettePage.commands {
        didSet {
            menuIndex = nil
            transcriptConfirmation = nil
            earlySave = nil
            visit.number += 1
        }
    }
    /// One showing of a page. Showing any page, even the same one again,
    /// starts a new visit, so work begun on the last one leaves this one be.
    struct Visit: Equatable {
        fileprivate var number = 0
    }
    private(set) var visit = Visit()
    /// Typing moves the selection back to the first match. A field ending its
    /// edit writes back the same text, which leaves the selection be.
    var query = "" {
        didSet {
            guard query != oldValue else { return }
            restartSearch()
            dictionaryNotice = nil
        }
    }
    /// A running session pins its row first, where the selection starts.
    private(set) var isSystemTranscriptionRunning = false
    /// The running session's file, or the last one's.
    var transcriptFile: URL?
    /// While off, no saved entry or history command shows.
    var keepsHistory = false
    private(set) var offersStats = false
    /// Pinned at the top of the commands page, under a running session's row, whether or not
    /// history is on. Oldest first.
    private(set) var unsaved: [UnsavedTranscript] = []
    /// Can answer an older search than the one typed.
    private(set) var unsavedMatches = UnsavedMatches()
    enum TranscriptDestination {
        case previousSearch, mainSearch
    }
    var transcriptConfirmation: TranscriptDestination?
    /// Asks whether to save a text that Aria still improves.
    var earlySave: TranscriptDestination?
    /// Oldest first.
    private(set) var sessions: [SavedSession] = []
    /// `nil` until read, when every word typed counts as unlisted.
    private var dictionary: ListedWords?
    var dictionaryWords: [String]? { dictionary?.words }
    /// The listed words the search matches, kept so a read of `items` doesn't
    /// search every word again.
    private var matchingWords: [PaletteCommand] = []
    private var settings: [Setting] = []
    private var matchingSettings: [PaletteCommand] = []
    var askedSetting: AskedEdit?
    private var dictionaryRead = 0
    private enum DictionaryReadState {
        case pending, edited, refreshingAfterEdit
    }
    private var dictionaryReadState: DictionaryReadState?
    /// Shown until the search changes.
    private(set) var dictionaryNotice: DictionaryNotice?
    var isConfirmingClear = false
    enum Renaming: Equatable {
        case entry(UInt64)
        case chat(ChatKey)
    }

    /// The selection holds still while something is renamed in place.
    private(set) var renaming: Renaming?
    var isRenaming: Bool { renaming != nil }
    var renamingID: UInt64? {
        if case .entry(let id) = renaming { id } else { nil }
    }
    var renamingTitle = ""
    private var titleBeforeRenaming = ""
    var isTitleEdited: Bool { renamingTitle != titleBeforeRenaming }
    private struct HistoryPick: Equatable {
        let search: String
        let command: HistorySection
    }
    private var historyPick: HistoryPick?
    private(set) var historySection: HistorySection?
    /// The one section the list keeps to. `nil` shows every section.
    private(set) var section: PaletteSection? {
        get { openLists.isEmpty ? historySection.map(PaletteSection.history) : openLists.last?.section }
        set {
            if openLists.isEmpty {
                if case .history(let section) = newValue { historySection = section } else { historySection = nil }
            } else {
                openLists[openLists.count - 1].section = newValue
            }
        }
    }
    private struct Attachment: Equatable {
        let entry: HistoryItem
        let offersNote: Bool
        let query: String
        let openLists: [OpenList]
        let selectedID: PaletteItem.ID?
    }
    private var attachment: Attachment?
    /// The entry a prompt runs on, shown as a chip in the search field. The
    /// list holds only prompts meanwhile.
    var input: HistoryItem? { attachment?.entry }
    enum Listing: Equatable {
        case settings
        case options(Setting.ID)
        case dictionary
        case models
        case chat(ChatGuide)
        case missingTranscripts
    }

    private struct OpenList: Equatable {
        let listing: Listing
        let replacedSearch: String
        let setting: Setting.ID?
        var section: PaletteSection?
    }
    private var openLists: [OpenList] = []
    /// The one list the page holds in place of the commands and history.
    var listing: Listing? { openLists.last?.listing }
    var isListingMicrophones: Bool { listing == .options(.row(.microphone)) }
    /// Whether the list, or the one it opened from, is every setting.
    var isInSettings: Bool { openLists.first?.listing == .settings }
    var usesSettings: Bool {
        if case .options = listing { true } else { isInSettings }
    }
    /// The setting whose list shows, or the selected one.
    var setting: Setting? {
        switch listing {
        case .options(let id): settings.first { $0.id == id }
        case .settings:
            selected?.command?.setting.flatMap { id in settings.first { $0.id == id } }
        case .dictionary, .models, .chat, .missingTranscripts, nil:
            openLists.last?.setting.flatMap { id in settings.first { $0.id == id } }
        }
    }
    var optionsHint: String? {
        guard case .options = listing, let control = setting?.control else { return nil }
        if let reason = control.offReason { return reason }
        if case .entry(let entry) = control.kind { return entry.hint }
        return nil
    }
    private var catalog: ModelCatalog? {
        didSet { modelSections = catalog.map(PaletteSectionList.models) }
    }
    private var modelSections: PaletteSectionList?
    private var modelItems: [PaletteItem] = []
    var catalogVisit: Visit? { listing == .models && page == .commands ? visit : nil }
    private(set) var isLoadingModels = false
    private(set) var modelDiscoveryFailure: String?
    var areModelsUnavailable: Bool { modelDiscoveryFailure != nil && catalog?.isEmpty == true }

    struct ModelSaveFailure: Equatable {
        private let id = UUID()
        let message = "Couldn’t confirm the model. Check Assistant settings."
    }
    var modelSaveFailure: ModelSaveFailure?
    private(set) var selectedIndex = 0 {
        didSet { if selectedIndex != oldValue { editFailure = nil } }
    }
    /// The row of the ⌘K list that Return runs. `nil` while the list is closed.
    private(set) var menuIndex: Int?
    /// Whether hovering selects a row. A pointer move turns it on. A key press or a left or right
    /// click turns it off. So a row that scrolls under the pointer after a key press leaves the
    /// selection be.
    var followsPointer = false
    /// The one thread held. A search, a section or a prompt input drops it.
    private(set) var thread: Thread?
    /// The thread still being read. Results that don't match it came too late.
    private(set) var threadRequest: ThreadRequest?
    /// The result the keys rest on in an open entry's page. `nil` rests on the entry itself.
    private(set) var focusedResultID: UInt64?
    /// Stays set on the page of its chat.
    var transcript: OpenTranscript?
    /// Escape goes back to the chat from a page opened on it, such as an ask's entry or
    /// the prompts to run on it.
    private(set) var returnsToChat = false
    /// The follow-up field's text. The chat page keeps its own, so opening a text from a chat
    /// keeps the chat's draft.
    var followUp: String {
        get { page == .chat ? chatFollowUp : textFollowUp }
        set {
            if page == .chat { chatFollowUp = newValue } else { textFollowUp = newValue }
        }
    }
    private var chatFollowUp = ""
    private var textFollowUp = ""
    var messageSelection = MessageSelection()
    var lineSelection = LineSelection()
    /// The prompt being written or edited. Closing the palette keeps it, for
    /// New Prompt or Edit Prompt to bring back.
    var draft: PromptDraft?
    var isConfirmingDiscard = false
    /// A draft opened over a changed one. It shows once the changed one is discarded.
    private var waitingDraft: PromptDraft?
    /// Why Edit Prompt couldn't read the file, and the row it was asked on.
    private var editFailure: EditFailure?
    /// New Prompt shows while the prompts are under the daemon's limit.
    var canAddPrompt = false
    var assistantName: String? {
        didSet { if assistantName != oldValue { clearSkills() } }
    }
    var assistantNames: [Aria_Daemon_V1_AssistantId: String] = [:]
    /// The steps left in Finish Setting Up Aria.
    private(set) var setupSteps = 0
    var announcement: ReleaseAnnouncement?
    private var upgradeCommand: PaletteCommand?
    enum SkillLoad {
        case idle, loading, failed
    }
    private(set) var skillLoad = SkillLoad.idle
    private var prompts: [PaletteCommand] = []
    private var skills: [PaletteCommand] = []
    private var history: HistoryState.Results?
    private var entries: [HistoryItem] {
        guard keepsHistory, let history, isHistoryCurrent else { return [] }
        return history.items
    }
    private var isHistoryCurrent: Bool { history?.query == query && history?.section == historySection }
    var awaitsHistory: Bool { sectionList == .history && !isHistoryCurrent }

    private struct EditFailure: Equatable {
        let failure: PromptDraft.Failure
        let rowID: PaletteItem.ID
    }

    /// Starts afresh each time the palette opens.
    mutating func reset(prompts: [Aria_Daemon_V1_Prompt], isSystemTranscriptionRunning: Bool) {
        self.prompts = Self.commands(for: prompts)
        self.isSystemTranscriptionRunning = isSystemTranscriptionRunning
        clearSkills()
        resetNavigation()
    }

    private mutating func resetNavigation() {
        followsPointer = false
        page = .commands
        openLists = []
        askedSetting = nil
        clearModels()
        historyPick = nil
        historySection = nil
        attachment = nil
        query = ""
        selectedIndex = 0
        textFollowUp = ""
        lineSelection = LineSelection()
        focusedResultID = nil
        transcript = nil
        isConfirmingClear = false
        isConfirmingDiscard = false
        waitingDraft = nil
        editFailure = nil
        renaming = nil
        dictionaryNotice = nil
        dropThread()
        leaveChat()
    }

    mutating func beginDictionaryRead() -> Int {
        dictionaryRead += 1
        dictionaryReadState = .pending
        return dictionaryRead
    }

    @discardableResult
    mutating func read(dictionary words: [String]?, request: Int) -> Bool {
        guard request == dictionaryRead, let state = dictionaryReadState else { return false }
        if state == .edited {
            // The snapshot may already include some edits. A fresh read gives their file order.
            dictionaryReadState = .refreshingAfterEdit
            return true
        }
        dictionaryReadState = nil
        if words == nil && state == .refreshingAfterEdit { return false }
        keepingSelection { model in
            model.dictionary = words.map(ListedWords.init)
            model.matchRows()
        }
        return false
    }

    mutating func record(_ edit: DictionaryEdit) {
        if dictionaryReadState != nil { dictionaryReadState = .edited }
        keepingSelection { model in
            var words = model.dictionary ?? ListedWords([])
            words.apply(edit)
            model.dictionary = words
            model.matchRows()
        }
    }

    private mutating func matchRows() {
        matchingWords =
            listing == .dictionary ? commandSearch.results(in: (dictionaryWords ?? []).map(PaletteCommand.word)) : []
        matchingSettings = listing == .settings ? commandSearch.results(in: sectionSettings) : []
    }

    private var sectionSettings: [PaletteCommand] {
        guard case .settings(let section) = section else { return settings.map { .setting($0) } }
        return settings.filter { $0.section == section }.map { .setting($0, showsSection: false) }
    }

    /// A resting selection rests again after `change`. Any other stays on its
    /// row, or where the row was, on the one after.
    private mutating func keepingSelection(_ change: (inout Self) -> Void) {
        let selectedID = selected?.id
        let isResting = selectedIndex == restingIndex
        change(&self)
        if isResting {
            selectedIndex = restingIndex
        } else {
            reselect(selectedID)
        }
    }

    mutating func replace(isSystemTranscriptionRunning isRunning: Bool) {
        keepingSelection { $0.isSystemTranscriptionRunning = isRunning }
        if listing == nil { menuIndex = nil }
    }

    /// Follows settings while the palette is open. The selection stays on its row.
    mutating func replace(prompts: [Aria_Daemon_V1_Prompt]) {
        let selectedID = selected?.id
        self.prompts = Self.commands(for: prompts)
        reselect(selectedID)
    }

    /// Follows setup while the palette is open. The selection stays on its row.
    mutating func replace(setupSteps: Int) {
        let selectedID = selected?.id
        self.setupSteps = setupSteps
        reselect(selectedID)
    }

    mutating func replace(upgrade: ModelUpgrade?) {
        let command = upgrade.map(PaletteCommand.reviewUpgrade)
        guard !query.isEmpty, section == nil, input == nil, listing == nil else {
            upgradeCommand = command
            return
        }
        let selectedID = selected?.id
        upgradeCommand = command
        reselect(selectedID)
    }

    mutating func replace(offersStats: Bool) {
        self.offersStats = offersStats
        if !offersStats, page == .stats { show(.commands) }
    }

    /// Follows the settings while the palette lists them. The selection stays on its row.
    mutating func replace(settings: [Setting]) {
        guard settings != self.settings else { return }
        let selectedID = selected?.id
        self.settings = settings
        matchRows()
        reselect(selectedID)
    }

    /// The selection stays on its row, since the answer can come long after the search was typed.
    mutating func replace(matches: UnsavedMatches) {
        guard matches != unsavedMatches else { return }
        let selectedID = selected?.id
        unsavedMatches = matches
        reselect(selectedID)
    }

    var needle: String { query.trimmingCharacters(in: .whitespaces) }

    /// Follows the daemon's list while the palette is open. The selection stays on its row. A page
    /// whose transcript left the list goes back to the commands page. The live page of a session
    /// that ended unsaved opens that session's unsaved transcript.
    mutating func replace(unsaved: [UnsavedTranscript], destination: TranscriptDestination = .previousSearch) {
        keepingSelection { $0.unsaved = unsaved }
        switch page {
        case .unsaved(let shown)
        where !unsaved.contains(where: { $0.name == shown.name }):
            leaveUnsaved(to: destination)
        case .liveTranscript where !isSystemTranscriptionRunning:
            guard let file = transcriptFile?.standardizedFileURL,
                let ended = unsaved.first(where: { $0.path.standardizedFileURL == file })
            else { return }
            show(.unsaved(ended))
        default:
            break
        }
    }

    mutating func leaveUnsaved(to destination: TranscriptDestination) {
        switch destination {
        case .previousSearch: show(.commands)
        case .mainSearch: resetNavigation()
        }
    }

    /// The selection stays on its row. The list of missing transcripts closes once they fit as
    /// rows.
    mutating func replace(sessions: [SavedSession]) {
        guard sessions != self.sessions else { return }
        keepingSelection { model in
            model.sessions = sessions
            if let list = model.openLists.last, list.listing == .missingTranscripts, !model.groupsMissing {
                model.openLists.removeLast()
                model.query = list.replacedSearch
            }
        }
    }

    static let missingRowLimit = 3

    var missing: [SavedSession] { sessions.filter { $0.state == .missing }.map(named) }

    /// The session whose file is gone while `entry` keeps its note and chats.
    func missingSession(of entry: UInt64) -> SavedSession? {
        sessions.first { $0.state == .missing && $0.entryID == entry }
    }

    private func named(_ session: SavedSession) -> SavedSession {
        guard session.standsForEntry, let id = session.entryID, let entry = entries.first(where: { $0.id == id })
        else { return session }
        var session = session
        session.entryName = entry.name
        return session
    }
    private var groupsMissing: Bool { missing.count > Self.missingRowLimit }

    mutating func listMissingTranscripts() {
        replaceSearch(with: .missingTranscripts)
        selectedIndex = 0
    }

    /// Whether `entry` is the running session's, which the live page shows as it grows.
    func isLive(_ entry: HistoryItem) -> Bool {
        guard isSystemTranscriptionRunning, let transcriptFile,
            case .systemTranscription(let transcript, _) = entry.kind
        else { return false }
        return URL(filePath: transcript).standardizedFileURL == transcriptFile.standardizedFileURL
    }

    /// What the running session's row reads before its entry has a title or an excerpt. `nil`
    /// for any other entry, which reads as its name.
    func liveName(of entry: HistoryItem) -> String? {
        isLive(entry) && entry.title == nil && entry.text.isEmpty ? "Transcribing…" : nil
    }

    private mutating func replaceSearch(with listing: Listing) {
        let opener = self.listing == .settings ? setting?.id : nil
        openLists.append(OpenList(listing: listing, replacedSearch: query, setting: opener))
        query = ""
        matchRows()
    }

    mutating func listSettings() {
        replaceSearch(with: .settings)
        selectedIndex = 0
    }

    mutating func listOptions(of id: Setting.ID) {
        replaceSearch(with: .options(id))
        selectedIndex = restingIndex
    }

    mutating func leaveList() {
        guard let list = openLists.popLast() else { return }
        if list.listing == .models { clearModels() }
        query = list.replacedSearch
        matchRows()
        if let setting = list.setting {
            selectCommand { $0.setting == setting }
            return
        }
        switch list.listing {
        case .chat(let guide): selectCommand { $0.adds(guide) }
        case .models: selectCommand { $0.action == .listModels }
        case .settings: selectCommand { $0.action == .openSettings(nil) }
        case .options(let id): selectCommand { $0.action == .listOptions(id) }
        case .dictionary: selectCommand { $0.action == .listDictionary }
        case .missingTranscripts:
            let row = PaletteItem.missingTranscripts(count: missing.count).id
            selectedIndex = items.firstIndex { $0.id == row } ?? restingIndex
        }
    }

    mutating func listModels(selection: ModelCatalog.Selection?) {
        visit.number += 1
        catalog = ModelCatalog(selection: selection)
        modelItems = []
        isLoadingModels = true
        modelDiscoveryFailure = nil
        modelSaveFailure = nil
        replaceSearch(with: .models)
        selectedIndex = 0
    }

    private mutating func clearModels() {
        catalog = nil
        modelItems = []
        isLoadingModels = false
        modelDiscoveryFailure = nil
        modelSaveFailure = nil
    }

    mutating func receive(_ group: ModelCatalog.Group, from visit: Visit) {
        guard catalogVisit == visit else { return }
        catalog?.receive(group)
        if section?.assistantID == group.assistant.id {
            section = .models(group.assistant.id, name: group.assistant.name)
        }
        refreshModels()
    }

    mutating func updateModels(_ selection: ModelCatalog.Selection) {
        guard listing == .models else { return }
        catalog?.update(selection)
        refreshModels()
    }

    mutating func finishModels(from visit: Visit, failure: String? = nil) {
        guard catalogVisit == visit else { return }
        isLoadingModels = false
        modelDiscoveryFailure = failure
    }

    private mutating func refreshModels() {
        let previous = selected?.id
        matchModels()
        if let previous {
            reselect(previous)
        } else {
            selectedIndex = restingIndex
        }
    }

    private mutating func matchModels() {
        guard let catalog else { return }
        let assistant = section?.assistantID
        modelItems = catalog.choices(matching: query, assistant: assistant).map {
            .command(.model($0, showsAssistant: assistant == nil))
        }
        let notices = catalog.notices.compactMap { notice in
            assistant == nil || notice.assistantID == assistant ? PaletteCommand.modelNotice(notice) : nil
        }
        modelItems += commandSearch.results(in: notices).map(PaletteItem.command)
    }

    /// Lists your dictionary's words, the first selected.
    mutating func listDictionary() {
        replaceSearch(with: .dictionary)
        selectedIndex = 0
    }

    private mutating func reselect(_ id: PaletteItem.ID?) {
        let items = items
        if let index = items.firstIndex(where: { $0.id == id }) {
            selectedIndex = index
        } else {
            selectedIndex = min(selectedIndex, max(items.count - 1, 0))
            menuIndex = nil
        }
    }

    /// Shows `draft`, unless a draft for the same prompt is kept and `replacing` is off. Any other
    /// kept draft with changes is discarded only once the user says so.
    mutating func open(_ draft: PromptDraft, replacing: Bool = false) {
        show(.prompt)
        guard let kept = self.draft else {
            self.draft = draft
            return
        }
        if !replacing && kept.id == draft.id {
            if kept.file == draft.file { self.draft?.reread(draft.contents) }
            return
        }
        if kept.hasChanges {
            waitingDraft = draft
            isConfirmingDiscard = true
        } else {
            self.draft = draft
        }
    }

    /// Drops the draft without saving. Shows the one waiting on it, if any,
    /// or else leaves the prompt page.
    mutating func discardDraft() {
        isConfirmingDiscard = false
        draft = waitingDraft
        waitingDraft = nil
        if draft == nil, page == .prompt { page = .commands }
    }

    mutating func keepDraft() {
        isConfirmingDiscard = false
        waitingDraft = nil
    }

    /// Why Edit Prompt didn't open, while its row stays selected on the
    /// commands page.
    var promptFailure: PromptDraft.Failure? {
        guard let editFailure, page == .commands, selected?.id == editFailure.rowID else { return nil }
        return editFailure.failure
    }

    mutating func failToEdit(on rowID: PaletteItem.ID, _ failure: PromptDraft.Failure) {
        editFailure = EditFailure(failure: failure, rowID: rowID)
    }

    /// Applies how the save of `saved` ended. A draft with nothing left to save closes. One changed
    /// meanwhile stays, now editing the saved prompt. A draft opened in its place is left alone.
    mutating func finishSave(
        of saved: PromptDraft, with outcome: Result<Aria_Daemon_V1_SavePromptResponse, PromptDraft.Failure>
    ) {
        guard draft?.identity == saved.identity else { return }
        switch outcome {
        case .success(let response):
            self.draft?.didSave(saved, as: response)
            if self.draft?.hasChanges == false { discardDraft() }
        case .failure(let failure): self.draft?.fail(failure)
        }
    }

    /// With no prompts there is nothing to run on an entry.
    func canAttach(_ entry: HistoryItem) -> Bool { entry.isTranscript || !prompts.isEmpty }

    /// The built-in note needs the final text.
    mutating func attach(_ entry: HistoryItem, isFinal: Bool = true) {
        guard canAttach(entry) else { return }
        attachment = Attachment(
            entry: entry, offersNote: entry.isTranscript && isFinal, query: query, openLists: openLists,
            selectedID: selected?.id)
        openLists = []
        dropThread()
        page = .commands
        query = ""
        selectedIndex = 0
    }

    private mutating func detach() {
        guard let attachment else { return }
        self.attachment = nil
        openLists = attachment.openLists
        query = attachment.query
        matchRows()
        let row = Self.historyRow(attachment.entry).id
        let items = items
        selectedIndex =
            items.firstIndex { $0.id == row } ?? items.firstIndex { $0.id == attachment.selectedID } ?? restingIndex
    }

    func promptName(_ id: String) -> String? {
        prompts.first { $0.action == .runPrompt(id: id) }?.title
    }

    mutating func startRenaming(_ entry: HistoryItem) {
        renaming = .entry(entry.id)
        renamingTitle = entry.title ?? ""
        titleBeforeRenaming = renamingTitle
    }

    mutating func startRenaming(_ chat: ChatKey) {
        renaming = .chat(chat)
        renamingTitle = chat.name
        titleBeforeRenaming = renamingTitle
    }

    mutating func stopRenaming() {
        renaming = nil
    }

    /// Keep the notice outside the resting selection so Return still runs the first result.
    var headerAnnouncement: ReleaseAnnouncement? {
        guard section == nil, input == nil, listing == nil, query.isEmpty else { return nil }
        return announcement
    }

    var commandSearch: PaletteCommandSearch {
        PaletteCommandSearch(query, allowsSlash: input == nil && listing == nil && section == nil)
    }

    var searchesHistory: Bool {
        input == nil && listing == nil && !commandSearch.searchesCommandsOnly
    }

    var chatGuide: ChatGuide? {
        if case .chat(let guide) = listing { guide } else { nil }
    }

    mutating func use(_ guide: ChatGuide) {
        replaceSearch(with: .chat(guide))
    }

    mutating func finishChatDraft() {
        openLists = []
        query = ""
    }

    mutating func startSkillLoad() {
        skillLoad = .loading
    }

    mutating func failSkillLoad() {
        skillLoad = .failed
    }

    private mutating func clearSkills() {
        skills = []
        skillLoad = .idle
    }

    mutating func replace(skills: [ChatGuide]) {
        skillLoad = .idle
        keepingSelection { model in model.skills = skills.map { .useGuide($0) } }
    }

    private var newChat: PaletteCommand? {
        guard query.contains(where: { !$0.isWhitespace }) else { return nil }
        return .startChat(query, assistantName: assistantName, guide: chatGuide)
    }

    private var canStartChat: Bool {
        page == .commands && !isRenaming && section == nil && input == nil && (listing == nil || chatGuide != nil)
    }

    var canDictate: Bool {
        if page == .chat { return !isRenaming && !followUp.contains { !$0.isWhitespace } }
        return canStartChat && newChat == nil
    }

    var sendCommand: PaletteCommand? {
        guard canStartChat else { return nil }
        if commandSearch.searchesCommandsOnly {
            guard let command = selected?.command, case .startChat = command.action else { return nil }
            return command
        }
        return newChat
    }

    var commands: [PaletteCommand] {
        switch listing {
        case .chat: return newChat.map { [$0] } ?? []
        case .settings: return matchingSettings
        case .options: return optionCommands
        case .models: return modelItems.compactMap(\.command)
        case .dictionary:
            return (unlistedWord.map { [.addWord($0)] } ?? []) + matchingWords
        case .missingTranscripts: return []
        case nil: break
        }
        guard input == nil else {
            let instructions = query.trimmingCharacters(in: .whitespacesAndNewlines)
            let prompts = (attachment?.offersNote == true ? [.builtInNote] : []) + prompts
            return commandSearch.results(in: prompts) + (instructions.isEmpty ? [] : [.oneOff(instructions)])
        }
        return commandSearch.results(in: pageCommands)
    }

    /// Typing offers only the typed value, so Return can't pick an option that happens to match.
    private var optionCommands: [PaletteCommand] {
        guard let setting, setting.control.isEnabled else { return [] }
        switch setting.control.kind {
        case .options(let options): return commandSearch.results(in: options.map { .option($0, of: setting) })
        case .entry(let entry):
            guard !query.isEmpty else { return entry.options.map { .option($0, of: setting) } }
            return entry.option(typing: query).map { [.option($0, of: setting)] } ?? []
        case .toggle, .changesElsewhere, .unknown: return []
        }
    }

    /// Every command the commands page offers with no prompt input, before search.
    /// Search breaks a tie by this order, so what a person uses most comes first.
    private var pageCommands: [PaletteCommand] {
        let usesSlash = commandSearch.searchesCommandsOnly
        let promptRows: [PaletteCommand]
        if usesSlash {
            promptRows = prompts.compactMap { prompt in
                guard case .runPrompt(let id) = prompt.action else { return nil }
                return .useGuide(.prompt(id: id, name: prompt.title))
            }
        } else {
            promptRows = prompts
        }
        var commands: [PaletteCommand] =
            [isSystemTranscriptionRunning ? .liveTranscript : .newTranscription, .newDictation, .ask(assistantName)]
            + promptRows
            + (canAddPrompt ? [.newPrompt] : []) + [
                .chooseMicrophone, .chooseAssistantModel, .dictionary, .pairPhone, .settings,
            ]
            + (offersStats ? [.stats] : []) + [.setUp]
            + (setupSteps > 0 ? [.finishSetup] : [])
            + (keepsHistory ? HistorySection.allCases.map(PaletteCommand.history) : [])
            // The daemon clears nothing while it records.
            + (keepsHistory && !isSystemTranscriptionRunning ? [.clearHistory] : [])
        if let upgradeCommand, section == nil, !query.trimmingCharacters(in: .whitespaces).isEmpty {
            commands.append(upgradeCommand)
        }
        if usesSlash { commands.append(contentsOf: skills) }
        return commands
    }

    /// With nothing typed, history entries take the commands' place: history
    /// loads page by page, so commands after it would never come into view.
    var items: [PaletteItem] {
        if listing == .models { return modelItems }
        if listing == .missingTranscripts { return matchingMissing.map(PaletteItem.session) }
        guard searchesHistory else { return commands.map(PaletteItem.command) }
        guard section == nil else { return threaded(entries) }
        let unsaved = matchingUnsaved
        // One row is enough for a call whose file is missing.
        let shown = Set(
            unsaved.compactMap {
                if case .session(let session) = $0, session.standsForEntry { session.entryID } else { nil }
            })
        let entries = threaded(entries.filter { !shown.contains($0.id) })
        guard !isShowingHistoryFirst else {
            return (isSystemTranscriptionRunning ? [.command(.liveTranscript)] : []) + unsaved + entries
        }
        var commands = commands.map(PaletteItem.command)
        var rows: [PaletteItem] = []
        // The unsaved rows go under the running session's, however well other commands match.
        if let live = commands.firstIndex(where: { $0.command?.action == .showLiveTranscript }) {
            rows.append(commands.remove(at: live))
        }
        rows += unsaved + commands + unsavedByWords + entries
        if let newChat { rows.append(.command(newChat)) }
        return rows
    }

    private var matchingUnsaved: [PaletteItem] {
        let missing = missing
        let sessions = sessions.filter(\.isShown).map(named)
        let rows =
            groupsMissing
            ? sessions.filter { $0.state != .missing }.map(PaletteItem.session)
                + [.missingTranscripts(count: missing.count)]
            : sessions.map(PaletteItem.session)
        guard !needle.isEmpty, !isNamingUnsaved else { return unsaved.map(PaletteItem.unsaved) + rows }
        return rows.filter { row in
            switch row {
            case .session(let session): session.names.contains { $0.matches(needle) }
            case .missingTranscripts(let count): SavedSession.missingTitle(count: count).matches(needle)
            default: false
            }
        }
    }

    /// The search matches the title that all unsaved transcripts share, so all of them show on top.
    private var isNamingUnsaved: Bool {
        [UnsavedTranscripts.title, "mac audio"].contains { $0.matches(needle) }
    }

    private var unsavedByWords: [PaletteItem] {
        guard unsavedMatches.query == needle, !isNamingUnsaved else { return [] }
        return unsaved.filter { unsavedMatches.names.contains($0.name) }.map(PaletteItem.unsaved)
    }

    private var matchingMissing: [SavedSession] {
        guard !needle.isEmpty else { return missing }
        return missing.filter { $0.names.contains { $0.matches(needle) } || $0.rowDetail(now: .now).matches(needle) }
    }

    var unlistedWord: String? {
        guard !commandSearch.searchesCommandsOnly else { return nil }
        let word = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard section == nil, listing == nil || listing == .dictionary, !word.isEmpty,
            dictionary?.contains(word) != true
        else { return nil }
        return word
    }

    /// Your dictionary's list rests past its Add row, which ⌘D does from any row.
    private var restingIndex: Int {
        if listing == .models, query.isEmpty {
            return modelItems.firstIndex { $0.command?.isChosen == true } ?? 0
        }
        if case .options = listing, query.isEmpty {
            return items.firstIndex { $0.command?.isChosen == true } ?? 0
        }
        return listing == .dictionary && unlistedWord != nil && items.count > 1 ? 1 : 0
    }

    private static func historyRow(_ entry: HistoryItem) -> PaletteItem {
        SavedChat(newest: entry).map(PaletteItem.chat) ?? .entry(entry)
    }

    private func threaded(_ entries: [HistoryItem]) -> [PaletteItem] {
        entries.flatMap { entry -> [PaletteItem] in
            let row = Self.historyRow(entry)
            guard case .entry = row, let thread, thread.isOpen, thread.entryID == entry.id else { return [row] }
            return [row] + thread.results.map(PaletteItem.result)
        }
    }

    /// The entry whose thread the selection opens or folds: the selected
    /// entry, when it has results, or the entry of a selected result.
    var threadEntry: HistoryItem? {
        switch selected {
        case .entry(let entry) where entry.resultCount > 0: entry
        case .result: thread.flatMap { thread in entries.first { $0.id == thread.entryID } }
        case .entry, .chat, .command, .unsaved, .session, .missingTranscripts, nil: nil
        }
    }

    func isThreadOpen(of entry: UInt64) -> Bool {
        thread?.entryID == entry && thread?.isOpen == true
    }

    /// Asks for `entry`'s results, replacing any request still out.
    mutating func requestThread(of entry: UInt64, opens: Bool) {
        threadRequest = ThreadRequest(entryID: entry, opens: opens)
    }

    /// Holds `entry`'s results if they are the ones asked for. They open as
    /// rows when asked to, or when they already were. The selection stays on
    /// its row. `nil` results couldn't be read.
    mutating func replace(results: [PromptResult]?, of entry: UInt64) {
        guard let request = threadRequest, request.entryID == entry else { return }
        threadRequest = nil
        if transcript?.entry == entry { transcript?.take(results: results) }
        guard let results else { return }
        let selectedID = selected?.id
        thread = Thread(entryID: entry, results: results, isOpen: request.opens || isThreadOpen(of: entry))
        menuIndex = nil
        selectedIndex = items.firstIndex { $0.id == selectedID } ?? selectedIndex
    }

    /// Folds the open thread, or one still opening. A selection inside it
    /// moves to its entry. Returns whether a thread was open.
    @discardableResult
    mutating func foldThread() -> Bool {
        if threadRequest?.opens == true { threadRequest = nil }
        guard let thread, thread.isOpen else { return false }
        let isInThread = selected?.result != nil
        self.thread?.isOpen = false
        menuIndex = nil
        if isInThread, let index = items.firstIndex(where: { $0.entry?.id == thread.entryID }) {
            selectedIndex = index
        }
        return true
    }

    private mutating func dropThread() {
        thread = nil
        threadRequest = nil
    }

    /// `entry`'s results, oldest first, as its page reads them.
    func threadResults(of entry: UInt64) -> [PromptResult] {
        guard let thread, thread.entryID == entry else { return [] }
        return thread.results.reversed()
    }

    /// The result the keys rest on, while it is still in `entry`'s thread.
    func focusedResult(on entry: UInt64) -> PromptResult? {
        threadResults(of: entry).first { $0.id == focusedResultID }
    }

    /// While true, the list hides the commands until something is typed. The digits still run
    /// their prompts.
    var isShowingHistoryFirst: Bool {
        section == nil && !entries.isEmpty && query.trimmingCharacters(in: .whitespaces).isEmpty
    }

    var selected: PaletteItem? {
        let items = items
        return items.indices.contains(selectedIndex) ? items[selectedIndex] : nil
    }

    /// A selection on the top row stays on top, so the newest entry is the one
    /// selected once history loads. Any other selection follows its row.
    mutating func replace(history: HistoryState.Results?) {
        let previous = selected
        let isResting = selectedIndex == restingIndex
        self.history = history
        // The entry page and a chat's tabs show this thread even when the list doesn't hold the
        // entry.
        let dropsThread = page != .entry && page != .chat
        if history == nil {
            if dropsThread { dropThread() }
            if previous?.historyItem != nil || previous?.result != nil {
                if page == .commands {
                    renaming = nil
                    menuIndex = nil
                }
                selectedIndex = restingIndex
                return
            }
        } else if dropsThread, let thread, !entries.contains(where: { $0.id == thread.entryID }) {
            dropThread()
        }
        if isResting {
            selectedIndex = restingIndex
            return
        }
        let items = items
        let selectedID = previous?.id
        if let index = items.firstIndex(where: { $0.id == selectedID }) {
            selectedIndex = index
        } else {
            selectedIndex = min(selectedIndex, max(items.count - 1, 0))
        }
    }

    /// The day to title above the row at `index`, when it starts one.
    func dayStarting(at index: Int, calendar: Calendar = .current) -> Date? {
        Self.dayStarting(at: index, in: items, calendar: calendar)
    }

    /// Takes `items` so a list can build them once per render, not once per row.
    static func dayStarting(at index: Int, in items: [PaletteItem], calendar: Calendar = .current) -> Date? {
        guard let entry = items[index].historyItem else { return nil }
        let day = calendar.startOfDay(for: entry.created)
        let previous = items[..<index].last { $0.historyItem != nil }?.historyItem
        guard let previous, calendar.startOfDay(for: previous.created) == day else { return day }
        return nil
    }

    mutating func select(_ id: PaletteItem.ID) {
        guard !isRenaming, let index = items.firstIndex(where: { $0.id == id }), index != selectedIndex
        else { return }
        selectedIndex = index
        menuIndex = nil
    }

    mutating func moveSelection(by step: Int) {
        let last = items.count - 1
        guard !isRenaming, last >= 0 else { return }
        selectedIndex = min(max(selectedIndex + step, 0), last)
        menuIndex = nil
    }

    mutating func toggleMenu(count: Int) {
        menuIndex = menuIndex == nil && count > 0 ? 0 : nil
    }

    mutating func moveMenu(by step: Int, count: Int) {
        guard let index = menuIndex else { return }
        menuIndex = min(max(index + step, 0), max(count - 1, 0))
    }

    /// Read-only, since hover runs on every pointer move and each write to the model redraws the
    /// palette.
    func hoverSelects(_ id: PaletteItem.ID) -> Bool {
        followsPointer && selected?.id != id
    }

    func hoverSelectsMenu(at index: Int) -> Bool {
        followsPointer && menuIndex != nil && menuIndex != index
    }

    mutating func selectMenu(at index: Int) {
        guard menuIndex != nil else { return }
        menuIndex = index
    }

    mutating func closeMenu() {
        menuIndex = nil
    }

    /// A digit runs a prompt only on the commands page with nothing typed, so
    /// digits can still be searched for.
    func command(forNumber number: Int) -> PaletteCommand? {
        guard page == .commands, listing == nil, input != nil || section == nil, query.isEmpty else {
            return nil
        }
        return prompts.first { $0.number == number }
    }

    /// ⌘ and a digit: that prompt, run on the selected entry, whatever is typed.
    func prompt(forNumber number: Int) -> (promptID: String, entry: HistoryItem)? {
        guard page == .commands, !isRenaming, input == nil, case .entry(let entry) = selected,
            case .runPrompt(let id)? = prompts.first(where: { $0.number == number })?.action
        else { return nil }
        return (id, entry)
    }

    var opensSettings: Bool {
        page == .commands && !isRenaming && input == nil && listing == nil
    }

    var sectionList: PaletteSectionList? {
        if listing == .settings { return .settings }
        if listing == .models { return modelSections }
        return keepsHistory && searchesHistory ? .history : nil
    }

    /// Moves to the next section pill, or the previous one, wrapping round
    /// past All. Returns whether the pills could move.
    mutating func cycleSection(by step: Int) -> Bool {
        guard page == .commands, !isRenaming, let sectionList, !sectionList.sections.isEmpty else { return false }
        let sections = sectionList.sections
        let count = sections.count + 1
        let index = section.flatMap { sections.firstIndex(of: $0) }.map { $0 + 1 } ?? 0
        let next = (index + step % count + count) % count
        show(section: next == 0 ? nil : sections[next - 1])
        return true
    }

    mutating func listHistory(_ section: HistorySection) {
        historyPick = HistoryPick(search: query, command: section)
        show(section: .history(section))
    }

    /// Keeps the list to one section, or to none.
    mutating func show(section: PaletteSection?) {
        if listing == nil, section == nil { historyPick = nil }
        self.section = section
        if sectionList?.keepsSearch != true, !query.isEmpty {
            query = ""
        } else {
            restartSearch()
        }
    }

    private mutating func restartSearch() {
        dropThread()
        if listing == .models {
            modelSaveFailure = nil
            matchModels()
        } else {
            matchRows()
        }
        selectedIndex = restingIndex
        menuIndex = nil
    }

    mutating func show(_ page: PalettePage) {
        self.page = page
        renaming = nil
        textFollowUp = ""
        if page == .liveTranscript { lineSelection = LineSelection() }
    }

    mutating func note(_ notice: DictionaryNotice, from visit: Visit) {
        guard visit == self.visit else { return }
        dictionaryNotice = notice
    }

    /// Also asks for the entry's thread, without opening it in the list.
    mutating func open(entry: UInt64, on tab: TranscriptTabs.Tab? = nil) {
        detach()
        show(.entry)
        focusedResultID = nil
        transcript = OpenTranscript(entry: entry)
        if let tab { transcript?.tabs.choose(tab) }
        requestThread(of: entry, opens: false)
    }

    /// Shows any tab but the chat, and keeps what is typed.
    mutating func show(tab: TranscriptTabs.Tab) {
        if page == .chat {
            let typed = followUp
            leaveChat()
            show(.entry)
            focusedResultID = nil
            followUp = typed
        }
        transcript?.tabs.choose(tab)
    }

    /// The chat on screen must be about `entry`.
    mutating func showChatTab(of entry: UInt64) {
        if transcript?.entry != entry {
            transcript = OpenTranscript(entry: entry)
            requestThread(of: entry, opens: false)
        }
        transcript?.tabs.hasChat = true
        transcript?.tabs.choose(.chat)
    }

    mutating func openChat() {
        show(.chat)
        detach()
        returnsToChat = true
        messageSelection = MessageSelection()
        followUp = ""
    }

    mutating func leaveChat() {
        if returnsToChat { page = .commands }
        returnsToChat = false
        messageSelection = MessageSelection()
        chatFollowUp = ""
    }

    /// Where Ask sends its question: the chat on screen, or a new one from any other page.
    /// `nil` while the one on screen is replying.
    func askTarget(shown: Chat?) -> AskTarget? {
        AskTarget(shown: page == .chat ? shown : nil)
    }

    /// Steps from `entry` through its results, stopping at either end.
    mutating func moveDetailFocus(by step: Int, on entry: UInt64) {
        guard !isRenaming else { return }
        let order = [nil] + threadResults(of: entry).map { Optional($0.id) }
        let index = order.firstIndex(of: focusedResultID) ?? 0
        focusedResultID = order[min(max(index + step, 0), order.count - 1)]
    }

    mutating func requestClose(afterTranscript destination: TranscriptDestination = .previousSearch) -> Bool {
        guard case .unsaved = page else { return true }
        transcriptConfirmation = destination
        return false
    }

    mutating func returnToSearch() {
        guard requestClose(afterTranscript: .mainSearch) else { return }
        resetNavigation()
    }

    /// Returns whether the palette closes.
    mutating func escape() -> Bool {
        if renaming != nil {
            renaming = nil
            return false
        }
        guard requestClose() else { return false }
        if page == .liveTranscript, !lineSelection.isResting {
            lineSelection = LineSelection()
            return false
        }
        if page == .prompt {
            if draft?.hasChanges == true {
                waitingDraft = nil
                isConfirmingDiscard = true
            } else {
                discardDraft()
            }
            return false
        }
        if page == .chat {
            if followUp.isEmpty { leaveChat() } else { followUp = "" }
            return false
        }
        if !followUp.isEmpty {
            followUp = ""
            return false
        }
        if page != .commands {
            page = returnsToChat && input == nil ? .chat : .commands
            return false
        }
        if foldThread() { return false }
        guard query.isEmpty else {
            query = ""
            return false
        }
        if input != nil {
            detach()
            if returnsToChat { page = .chat }
            return false
        }
        if !openLists.isEmpty {
            leaveList()
            return false
        }
        if historySection != nil {
            let pick = historyPick
            show(section: nil)
            if let pick {
                query = pick.search
                selectCommand { $0.action == .showHistory(pick.command) }
            }
            return false
        }
        return true
    }

    private mutating func selectCommand(where isMatch: (PaletteCommand) -> Bool) {
        selectedIndex = items.firstIndex { $0.command.map(isMatch) == true } ?? restingIndex
    }

    private static func commands(for prompts: [Aria_Daemon_V1_Prompt]) -> [PaletteCommand] {
        prompts.enumerated().map { index, prompt in
            PaletteCommand(
                id: "prompt:\(prompt.id)",
                title: prompt.name,
                symbol: "text.bubble",
                number: index < numberKeyCount ? index + 1 : nil,
                chord: prompt.storedChord,
                action: .runPrompt(id: prompt.id)
            )
        }
    }
}

extension String {
    fileprivate func matches(_ needle: String) -> Bool { localizedStandardContains(needle) }
}

/// Your dictionary's words in file order, with a lookup a keystroke can afford.
private struct ListedWords: Equatable {
    private(set) var words: [String] = []
    private var lookup: Set<String> = []

    /// A word listed twice is one row, with one id.
    init(_ words: [String]) {
        for word in words { insert(word) }
    }

    func contains(_ word: String) -> Bool { lookup.contains(word) }

    mutating func apply(_ edit: DictionaryEdit) {
        switch edit {
        case .added(let word), .alreadyListed(let word): insert(word)
        case .removed(let word), .notListed(let word):
            if lookup.remove(word) != nil { words.removeAll { $0 == word } }
        }
    }

    private mutating func insert(_ word: String) {
        if lookup.insert(word).inserted { words.append(word) }
    }
}
