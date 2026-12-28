enum PromptSource: Equatable, Sendable {
    case stored(id: String)
    case oneOff(instructions: String)
    /// Aria's own prompt for a call.
    case builtInNote
    /// The daemon knows this note's instructions, and sends it only to `assistant`. `nil` joins a
    /// note being written and sends nothing.
    case callNote(sessionID: String, assistant: Aria_Daemon_V1_AssistantId?)

    static let builtInNoteTitle = "Note"
}
