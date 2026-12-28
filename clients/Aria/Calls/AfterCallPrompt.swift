enum AfterCallPrompt: Equatable, Sendable {
    case builtInNote
    case stored(id: String)
    case nothing

    private static let promptPrefix = "prompt:"

    /// An older daemon sends an empty string.
    init(_ wire: String) {
        if wire.isEmpty || wire == "note" {
            self = .builtInNote
        } else if wire.hasPrefix(Self.promptPrefix) {
            self = .stored(id: String(wire.dropFirst(Self.promptPrefix.count)))
        } else {
            self = .nothing
        }
    }

    var wire: String {
        switch self {
        case .builtInNote: "note"
        case .stored(let id): Self.promptPrefix + id
        case .nothing: "none"
        }
    }

    private var source: PromptSource? {
        switch self {
        case .builtInNote: .builtInNote
        case .stored(let id): .stored(id: id)
        case .nothing: nil
        }
    }

    /// `nil` when nothing runs, which includes a chosen prompt that was removed or turned off.
    func name(among enabled: [Aria_Daemon_V1_Prompt]) -> String? {
        switch self {
        case .builtInNote: PromptSource.builtInNoteTitle
        case .stored(let id): enabled.first { $0.id == id }?.name
        case .nothing: nil
        }
    }

    /// What the settings run after a call. History has to be on, since the note is saved under the
    /// call's entry.
    static func prompt(in settings: Aria_Daemon_V1_Settings) -> EndedSession.Prompt? {
        guard settings.historyEnabled else { return nil }
        let choice = AfterCallPrompt(settings.transcriptionAfterCall)
        return choice.name(among: settings.prompts.entries.filter(\.enabled))
            .map { .init(name: $0, source: choice.source) }
    }
}
