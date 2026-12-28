struct TranscriptTabs: Equatable {
    enum Tab: Hashable {
        /// A prompt's tab until its result is saved.
        case note
        case result(PromptResult.ID)
        case transcript
        case chat
    }

    struct Item: Equatable, Identifiable {
        let tab: Tab
        let title: String

        var id: Tab { tab }

        var symbol: String {
            switch tab {
            case .note, .result: "text.alignleft"
            case .transcript: "waveform"
            case .chat: "bubble.left"
            }
        }
    }

    /// Oldest first.
    var results: [PromptResult] = []
    var note: String?
    var hasChat = false
    private var chosen: Tab?

    var items: [Item] {
        (note.map { [Item(tab: .note, title: $0)] } ?? [])
            + results.map { Item(tab: .result($0.id), title: $0.promptName) }
            + [Item(tab: .transcript, title: "Transcript")]
            + (hasChat ? [Item(tab: .chat, title: "Chat")] : [])
    }

    /// The tab the person chose, while it exists. Otherwise the first.
    var current: Tab {
        let items = items
        if let chosen, items.contains(where: { $0.tab == chosen }) { return chosen }
        return items.first?.tab ?? .transcript
    }

    var result: PromptResult? {
        guard case .result(let id) = current else { return nil }
        return results.first { $0.id == id }
    }

    mutating func choose(_ tab: Tab) { chosen = tab }

    /// Wraps around the ends. `nil` when there is no other tab.
    func tab(by step: Int) -> Tab? {
        let items = items
        guard items.count > 1, let index = items.firstIndex(where: { $0.tab == current }) else { return nil }
        return items[((index + step) % items.count + items.count) % items.count].tab
    }

    /// A note on screen gives way to its result.
    mutating func show(results: [PromptResult]) {
        let old = Set(self.results.map(\.id))
        let wasOnNote = current == .note
        self.results = results.sorted { $0.id < $1.id }
        if wasOnNote, let new = self.results.last, !old.contains(new.id) { chosen = .result(new.id) }
    }
}

struct TranscriptNote: Equatable {
    enum State: Equatable {
        case writing
        case failed(PromptRun.Failure)
    }

    let title: String
    let state: State
}
