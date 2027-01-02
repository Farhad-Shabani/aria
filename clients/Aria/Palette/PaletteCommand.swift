/// One row on the palette's commands page.
struct PaletteCommand: Equatable, Identifiable, Searchable {
    enum Action: Equatable {
        case showLiveTranscript
        case startTranscription
        case startDictation
        case startAsk
        case startChat(String, guide: ChatGuide? = nil)
        case useGuide(ChatGuide)
        case runPrompt(id: String)
        /// `nil` opens the window without picking a page.
        case openSettings(SettingsPaneRequest.Destination?)
        case openSettingsFile
        case listOptions(Setting.ID)
        case changeSetting(SettingEdit, title: String)
        case openSetup
        case showPhonePairing
        case showStats
        case listModels
        case chooseModel(ModelChoice)
        case showHistory(HistorySection)
        case clearHistory
        case newPrompt
        /// Instructions typed or spoken for one run on the prompt input.
        case runOneOff(String)
        case runBuiltInNote
        case addWord(String)
        case listDictionary
        /// A word your dictionary lists. ⌘⌫ removes it.
        case listedWord(String)

        /// Whether it only adds a chip to the search field and leaves the keys there. Tab runs
        /// these, so none may send, record, save, or close the palette.
        var addsChip: Bool {
            switch self {
            case .useGuide, .showHistory, .listOptions, .listModels, .listDictionary: true
            case .showLiveTranscript, .startTranscription, .startDictation, .startAsk, .startChat, .runPrompt,
                .openSettings, .openSettingsFile, .changeSetting, .openSetup, .showPhonePairing, .showStats,
                .chooseModel, .clearHistory, .newPrompt, .runOneOff, .runBuiltInNote, .addWord, .listedWord:
                false
            }
        }
    }

    let id: String
    let title: String
    let symbol: Symbol
    /// The digit key that runs it while nothing is typed. Only the first nine
    /// prompts have one.
    let number: Int?
    let chord: Chord?
    /// Search matches these as well as the title.
    var keywords: [String] = []
    /// The choice the setting holds now. Its row shows a checkmark.
    var isChosen = false
    var detail: String?
    /// The setting the row stands for.
    var setting: Setting.ID?
    /// What a setting holds now.
    var value: String?
    var offReason: String?
    let action: Action

    static func liveTranscript(
        name: String = SessionFlow.transcriptTitle(callName: nil), state: String = "Transcribing"
    ) -> PaletteCommand {
        PaletteCommand(
            id: "live-transcript", title: name, symbol: "waveform", number: nil, chord: nil,
            keywords: ["live transcript", "transcribe", "system audio", "mac audio", "call", "meeting"],
            detail: state, action: .showLiveTranscript)
    }
    static let newTranscription = PaletteCommand(
        id: "new-transcription", title: "Transcribe", symbol: "waveform", number: nil, chord: nil,
        keywords: ["system audio", "mac audio", "call", "meeting"], action: .startTranscription)
    static let newDictation = PaletteCommand(
        id: "new-dictation", title: "New Dictation", symbol: "mic", number: nil, chord: nil,
        action: .startDictation)
    static func ask(_ assistantName: String?) -> PaletteCommand {
        PaletteCommand(
            id: "new-chat", title: "Ask \(assistantName ?? "Your Assistant")", symbol: "bubble.left", number: nil,
            chord: nil, keywords: ["question", "chat"], action: .startAsk)
    }
    private static let startChatTitle = "Start New Chat"

    static func startChat(_ question: String, assistantName: String?, guide: ChatGuide?) -> PaletteCommand {
        PaletteCommand(
            id: "chat:typed", title: startChatTitle, symbol: "bubble.left", number: nil, chord: nil,
            detail: assistantName, action: .startChat(question, guide: guide))
    }
    static func useGuide(_ guide: ChatGuide, message: String? = nil) -> PaletteCommand {
        let id: String
        let detail: String
        switch guide {
        case .prompt(let promptID, _):
            id = "prompt-\(promptID)"
            detail = "Prompt"
        case .skill(let name, _):
            id = "skill-\(name)"
            detail = "Skill"
        }
        if let message {
            return PaletteCommand(
                id: "chat:\(id)", title: startChatTitle, symbol: guide.symbol, number: nil,
                chord: nil, detail: detail, action: .startChat(message, guide: guide))
        }
        return PaletteCommand(
            id: id, title: guide.name, symbol: guide.symbol, number: nil, chord: nil,
            detail: detail, action: .useGuide(guide))
    }
    func adds(_ guide: ChatGuide) -> Bool {
        if case .prompt(let promptID, _) = guide, action == .runPrompt(id: promptID) { return true }
        return id == Self.useGuide(guide).id
    }
    static func history(_ section: HistorySection) -> PaletteCommand {
        PaletteCommand(
            id: "history-\(section)", title: section.title, symbol: section.symbol, number: nil, chord: nil,
            keywords: ["history", section.searchName], action: .showHistory(section))
    }
    /// No key: clearing everything takes typing its name and confirming.
    static let clearHistory = PaletteCommand(
        id: "clear-history", title: "Clear All History…", symbol: "trash", number: nil, chord: nil,
        action: .clearHistory)
    static let newPrompt = PaletteCommand(
        id: "new-prompt", title: "New Prompt…", symbol: "square.and.pencil", number: nil, chord: nil,
        action: .newPrompt)
    static let builtInNote = PaletteCommand(
        id: "built-in-note", title: PromptSource.builtInNoteTitle, symbol: "text.alignleft", number: nil, chord: nil,
        keywords: ["short note", "summary"], action: .runBuiltInNote)

    static func oneOff(_ instructions: String) -> PaletteCommand {
        PaletteCommand(
            id: "one-off", title: "Run “\(instructions)”", symbol: "sparkles", number: nil, chord: nil,
            action: .runOneOff(instructions))
    }
    static func addWord(_ word: String) -> PaletteCommand {
        PaletteCommand(
            id: "dictionary", title: "Add “\(word)” to Dictionary", symbol: "text.badge.plus", number: nil,
            chord: nil, action: .addWord(word))
    }
    static let dictionary = PaletteCommand(
        id: "list-dictionary", title: "Dictionary…", symbol: "character.book.closed", number: nil, chord: nil,
        keywords: ["words", "vocabulary"], action: .listDictionary)
    static func word(_ word: String) -> PaletteCommand {
        PaletteCommand(
            id: "word-\(word)", title: word, symbol: "textformat", number: nil, chord: nil,
            action: .listedWord(word))
    }
    static let settings = PaletteCommand(
        id: "settings", title: "Settings…", symbol: "gearshape", number: nil, chord: nil,
        action: .openSettings(nil))
    /// `showsSection` where rows from several sections mix.
    static func setting(_ setting: Setting, showsSection: Bool = true) -> PaletteCommand {
        PaletteCommand(
            id: "setting-\(setting.id)", title: setting.title, symbol: setting.symbol, number: nil, chord: nil,
            keywords: setting.keywords, detail: showsSection ? setting.section?.title ?? "Settings" : nil,
            setting: setting.id, value: setting.control.value, offReason: setting.control.offReason,
            action: action(for: setting))
    }
    private static func action(for setting: Setting) -> Action {
        switch setting.picker {
        case .assistantModels: return .listModels
        case .phonePairing: return .showPhonePairing
        case .setup: return .openSetup
        case nil: break
        }
        guard setting.control.isEnabled else { return .openSettings(setting.destination) }
        switch setting.control.kind {
        case .toggle(let isOn, let edit): return .changeSetting(edit, title: isOn ? "Turn Off" : "Turn On")
        case .options, .entry: return .listOptions(setting.id)
        case .changesElsewhere, .unknown: return setting.destination.map(Action.openSettings) ?? .openSettingsFile
        }
    }
    static func option(_ option: SettingOption, of setting: Setting) -> PaletteCommand {
        var detail: String?
        var action = Action.changeSetting(option.edit, title: "Use")
        if case .speechModel(let model, let language) = option.edit {
            detail = model.label
            if let size = option.downloadSize {
                detail = "\(model.label) · \(size)"
                action = .openSettings(.language(language))
            }
        }
        return PaletteCommand(
            id: "option-\(option.id)", title: option.title, symbol: option.isChosen ? "checkmark" : setting.symbol,
            number: nil, chord: nil, isChosen: option.isChosen, detail: detail, action: action)
    }
    static let finishSetup = PaletteCommand(
        id: "finish-setup", title: "\(SettingsPane.finishSetup.title)…", symbol: SettingsPane.finishSetup.symbol,
        number: nil, chord: nil, keywords: ["setup"], action: .openSettings(.pane(.finishSetup)))
    static func reviewUpgrade(_ upgrade: ModelUpgrade) -> PaletteCommand {
        PaletteCommand(
            id: "upgrade-\(upgrade.id)", title: "Review \(upgrade.label) Upgrade…", symbol: "arrow.down.to.line",
            number: nil, chord: nil, keywords: [SettingsRow.speechModel.title, "update"],
            action: .openSettings(.row(.speechModel)))
    }
    static let pairPhone = PaletteCommand(
        id: "pair-phone", title: "Pair Your iPhone", symbol: SettingsPane.phone.symbol, number: nil, chord: nil,
        keywords: ["phone", "pairing", "qr code"], action: .showPhonePairing)
    static let stats = PaletteCommand(
        id: "stats", title: SettingsPane.stats.title, symbol: SettingsPane.stats.symbol, number: nil, chord: nil,
        keywords: SettingsPane.stats.keywords, action: .showStats)
    static let chooseMicrophone = PaletteCommand(
        id: "choose-microphone", title: "Choose Microphone…", symbol: "mic", number: nil, chord: nil,
        keywords: ["microphone", "input", "airpods"], action: .listOptions(.row(.microphone)))
    static let chooseAssistantModel = PaletteCommand(
        id: "choose-assistant-model", title: "Choose Assistant Model…", symbol: "sparkles", number: nil, chord: nil,
        keywords: ["model", "models", "provider"], action: .listModels)
    static func model(_ choice: ModelChoice, showsAssistant: Bool) -> PaletteCommand {
        PaletteCommand(
            id: choice.rowID, title: choice.name, symbol: choice.isChosen ? "checkmark" : "sparkles",
            number: nil, chord: nil, isChosen: choice.isChosen,
            detail: showsAssistant || choice.endpoint != nil ? choice.source : nil, action: .chooseModel(choice))
    }
    static func modelNotice(_ notice: ModelCatalog.Notice) -> PaletteCommand {
        PaletteCommand(
            id: "model-notice-\(notice.assistantID.rawValue)-\(notice.source)", title: notice.source,
            symbol: "gearshape", number: nil, chord: nil,
            keywords: [notice.status], detail: notice.status, action: .openSettings(.row(.assistant)))
    }
    static let setUp = PaletteCommand(
        id: "set-up", title: "Set Up Aria…", symbol: "wand.and.stars", number: nil, chord: nil,
        keywords: ["setup"], action: .openSetup)
}

extension ChatGuide {
    var symbol: Symbol {
        switch self {
        case .prompt: "text.bubble"
        case .skill: "sparkles"
        }
    }
}
