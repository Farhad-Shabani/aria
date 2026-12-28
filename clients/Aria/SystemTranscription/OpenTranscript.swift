struct OpenTranscript: Equatable {
    let entry: UInt64
    var tabs = TranscriptTabs()
    /// Which tab comes first is unknown until the results are read once.
    private(set) var isLoading = true
    private var isNoteEnding = false
    /// What takes the ending note's place.
    private var nextNote: String?

    init(entry: UInt64) { self.entry = entry }

    /// Returns whether to read the results again. A note that ended keeps its tab until its result
    /// can take its place.
    mutating func follow(note: String?, hasChat: Bool) -> Bool {
        tabs.hasChat = hasChat
        guard let shown = tabs.note, isNoteEnding || shown != note else {
            tabs.note = note
            return false
        }
        // A read under way can miss the result of a note that ended since.
        guard !isNoteEnding || nextNote != note else { return false }
        nextNote = note
        isNoteEnding = true
        return true
    }

    /// `nil` when they couldn’t be read.
    mutating func take(results: [PromptResult]?) {
        isLoading = false
        let isOnNote = tabs.current == .note
        if let results { tabs.show(results: results) }
        if isNoteEnding {
            tabs.note = nextNote
        } else if isOnNote {
            // Older results must not move the reader off a note that is still being written.
            tabs.choose(.note)
        }
        isNoteEnding = false
    }
}
