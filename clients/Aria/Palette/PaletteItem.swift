/// One row on the commands page, where a prompt result shows in an open thread.
enum PaletteItem: Identifiable, Equatable {
    case command(PaletteCommand)
    case entry(HistoryItem)
    case chat(SavedChat)
    case result(PromptResult)
    case unsaved(UnsavedTranscript)
    case session(SavedSession)
    case missingTranscripts(count: Int)

    var id: String {
        switch self {
        case .command(let command): command.id
        case .entry(let entry): "entry-\(entry.id)"
        // Leaves out the newest ask, which changes as the chat goes on, so the selection stays.
        case .chat(let chat):
            "chat-\(chat.key.assistantID.rawValue)-\(chat.key.name)"
        case .result(let result): "result-\(result.id)"
        case .unsaved(let transcript): "unsaved-\(transcript.name)"
        case .session(let session): "session-\(session.id)"
        // Leaves out the count, so the selection stays as transcripts are restored.
        case .missingTranscripts: "missing-transcripts"
        }
    }

    /// Read aloud when the selection moves, since focus stays in the field.
    var spokenTitle: String {
        switch self {
        case .command(let command):
            ([command.title, command.value, command.detail, command.offReason].compactMap(\.self)
                + (command.isChosen ? ["chosen"] : [])).joined(separator: ", ")
        case .entry(let entry) where entry.resultCount > 0:
            "\(entry.name), \(PromptResult.countLabel(entry.resultCount))"
        case .entry(let entry): entry.name
        case .chat(let chat): "\(chat.name), chat"
        case .result(let result): "\(result.promptName) result"
        case .unsaved(let transcript):
            "\(UnsavedTranscripts.title), \(transcript.startedAt.formatted(date: .abbreviated, time: .shortened))"
        case .session(let session): "\(session.title), \(session.rowDetail(now: .now))"
        case .missingTranscripts(let count): SavedSession.missingTitle(count: count)
        }
    }

    /// Whether Return can type the row's saved text into the app in front. A chat's text is its
    /// newest reply.
    var isTypable: Bool {
        switch self {
        case .entry(let entry): entry.canCopy
        case .chat(let chat): chat.newest.canCopy
        case .result: true
        case .command, .unsaved, .session, .missingTranscripts: false
        }
    }

    var command: PaletteCommand? {
        if case .command(let command) = self { command } else { nil }
    }

    var entry: HistoryItem? {
        if case .entry(let entry) = self { entry } else { nil }
    }

    var result: PromptResult? {
        if case .result(let result) = self { result } else { nil }
    }

    var historyItem: HistoryItem? {
        switch self {
        case .entry(let entry): entry
        case .chat(let chat): chat.newest
        case .command, .result, .unsaved, .session, .missingTranscripts: nil
        }
    }
}

/// A chat as history lists it: once, at its newest ask.
struct SavedChat: Equatable {
    let key: ChatKey
    let newest: HistoryItem

    init?(newest: HistoryItem) {
        guard let key = newest.chat else { return nil }
        self.key = key
        self.newest = newest
    }

    var name: String { key.name }
}
