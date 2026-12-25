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
        /// `nil` opens the pane Settings last showed.
        case openSettings(SettingsPaneRequest.Destination?)
        case openSetup
        case showPhonePairing
        case listMicrophones
        case listModels
        case chooseModel(ModelChoice)
        /// A choice `Microphones.choices` lists, by the id the setting stores.
        case useMicrophone(id: String)
        case showHistory(HistorySection)
        case clearHistory
        case newPrompt
        /// Instructions typed or spoken for one run on the prompt input.
        case runOneOff(String)
        case addWord(String)
        case listDictionary
        /// A word your dictionary lists. ⌘⌫ removes it.
        case listedWord(String)

        /// Whether it only adds a chip to the search field and leaves the keys there. Tab runs
        /// these, so none may send, record, save, or close the palette.
        var addsChip: Bool {
            switch self {
            case .useGuide, .showHistory, .listMicrophones, .listModels, .listDictionary: true
            case .showLiveTranscript, .startTranscription, .startDictation, .startAsk, .startChat, .runPrompt,
                .openSettings, .openSetup, .showPhonePairing, .chooseModel, .useMicrophone, .clearHistory,
                .newPrompt, .runOneOff, .addWord, .listedWord:
                false
            }
        }
    }

    let id: String
    let title: String
    let symbol: String
    /// The digit key that runs it while nothing is typed. Only the first nine
    /// prompts have one.
    let number: Int?
    let chord: Chord?
    /// A key that runs it from the commands page, whatever is typed.
    var key: PaletteKey?
    /// Search matches these as well as the title.
    var keywords: [String] = []
    /// The choice the setting holds now. Its row shows a checkmark.
    var isChosen = false
    var detail: String?
    let action: Action

    static let liveTranscript = PaletteCommand(
        id: "live-transcript", title: "Live Transcript", symbol: "waveform", number: nil, chord: nil,
        keywords: ["transcribe", "system audio", "mac audio"], action: .showLiveTranscript)
    static let newTranscription = PaletteCommand(
        id: "new-transcription", title: "Transcribe System Audio", symbol: "waveform", number: nil, chord: nil,
        keywords: ["mac audio"], action: .startTranscription)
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
        key: .settings, action: .openSettings(nil))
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
    static let chooseMicrophone = PaletteCommand(
        id: "choose-microphone", title: "Choose Microphone…", symbol: "mic", number: nil, chord: nil,
        keywords: ["microphone", "input", "airpods"], action: .listMicrophones)
    static let chooseAssistantModel = PaletteCommand(
        id: "choose-assistant-model", title: "Choose Assistant Model…", symbol: "sparkles", number: nil, chord: nil,
        keywords: ["model", "models", "provider"], action: .listModels)
    static func model(_ choice: ModelChoice) -> PaletteCommand {
        PaletteCommand(
            id: choice.rowID, title: choice.name, symbol: choice.isChosen ? "checkmark" : "sparkles",
            number: nil, chord: nil, isChosen: choice.isChosen, detail: choice.source, action: .chooseModel(choice))
    }
    static func modelNotice(_ notice: ModelCatalog.Notice) -> PaletteCommand {
        PaletteCommand(
            id: "model-notice-\(notice.source)", title: notice.source, symbol: "gearshape", number: nil, chord: nil,
            keywords: [notice.status], detail: notice.status, action: .openSettings(.row(.assistant)))
    }
    static func microphone(_ choice: Microphones.Choice, isChosen: Bool) -> PaletteCommand {
        PaletteCommand(
            id: "microphone-\(choice.id)", title: choice.title, symbol: isChosen ? "checkmark" : "mic", number: nil,
            chord: nil, isChosen: isChosen, action: .useMicrophone(id: choice.id))
    }
    static let setUp = PaletteCommand(
        id: "set-up", title: "Set Up Aria…", symbol: "wand.and.stars", number: nil, chord: nil,
        keywords: ["setup"], action: .openSetup)
}

extension ChatGuide {
    var symbol: String {
        switch self {
        case .prompt: "text.bubble"
        case .skill: "sparkles"
        }
    }
}
