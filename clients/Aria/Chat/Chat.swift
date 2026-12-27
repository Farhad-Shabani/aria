import Foundation

struct ChatKey: Hashable, Sendable {
    /// A chat's name is one line of at most this many bytes.
    static let nameLimit = 128

    let assistantID: Aria_Daemon_V1_AssistantId
    let name: String
}

/// The asks sent under one name, oldest first.
struct Chat: Identifiable, Equatable {
    /// Tells chats apart in this app run. The key can't: it's `nil` until the daemon names the
    /// chat, and a rename changes it.
    let id: Int
    /// `nil` for a new chat until the daemon names it in the reply to its first ask.
    private(set) var key: ChatKey?
    /// The folder its asks run in, as far as the app knows. The daemon records the folder each
    /// ask runs in.
    let folder: String?
    private(set) var asks: [ChatAsk] = []
    /// The cursor for the saved asks older than these. `nil` once none are left.
    private(set) var older: UInt64?
    /// The text the chat is about, which the assistant reads ahead of a new session's question.
    private(set) var quote: String?
    /// The entry of the transcript the chat is about, as history keeps it.
    private(set) var transcript: UInt64?

    init(id: Int, key: ChatKey?, folder: String?, quote: String? = nil) {
        self.id = id
        self.key = key
        self.folder = folder
        self.quote = quote
    }

    var isReplying: Bool { asks.contains(where: \.isRunning) }

    /// Whether the ask that quoted history entry `entry` still runs, for that entry's row.
    func isReplying(quoting entry: UInt64) -> Bool {
        asks.contains { $0.quotedEntry == entry && $0.isRunning }
    }

    var hasLostAsk: Bool { asks.contains(where: \.isLost) }

    /// The daemon stops a chat by its key, so an unnamed chat can't stop.
    var canStop: Bool { key != nil && isReplying }

    func entry(of ask: ChatAsk) -> HistoryItem? {
        guard let id = ask.entryID else { return nil }
        let message: String?
        if case .failed(let reason, _) = ask.state { message = reason } else { message = nil }
        return HistoryItem(
            id: id, kind: .ask(reply: ask.reply), created: ask.created, project: folder, chat: key,
            text: ask.question, resultCount: ask.resultCount, status: message == nil ? .success : .deliveryFailed,
            message: message)
    }

    mutating func append(_ ask: ChatAsk) {
        asks.append(ask)
    }

    /// Skips a saved ask already here, matched by history entry, so the copy on screen stays.
    mutating func merge(_ page: ChatPage) {
        add(page.asks)
        older = page.older
        quote = page.quote ?? quote
        transcript = page.transcript ?? transcript
    }

    mutating func rename(to key: ChatKey) {
        self.key = key
    }

    /// Matches the asks the daemon runs or has waiting by ticket. A lost ask goes on, and one
    /// not here goes last. `heard` holds the events the stream brought during the listing, which
    /// those asks missed.
    mutating func merge(_ pending: [Aria_Daemon_V1_PendingAsk], heard: [Aria_Daemon_V1_ChatEvent?]) {
        var listed: Set<ChatAsk.ID> = []
        for ask in pending {
            if let index = asks.firstIndex(where: { $0.ticket == ask.ticket }) {
                asks[index].goesOn(ask)
                listed.insert(asks[index].id)
            } else {
                let shown = ChatAsk(pending: ask)
                asks.append(shown)
                listed.insert(shown.id)
            }
        }
        for event in heard {
            for index in asks.indices where listed.contains(asks[index].id) { asks[index].apply(event) }
            dropSavedCopy(endedBy: event)
        }
    }

    /// Lost asks that `pending` no longer lists. These ended while the stream was gone.
    func lost(notIn pending: [Aria_Daemon_V1_PendingAsk]) -> Set<ChatAsk.ID> {
        let tickets = Set(pending.map(\.ticket))
        let ended = asks.filter { ask in
            guard ask.isLost, let ticket = ask.ticket else { return false }
            return !tickets.contains(ticket)
        }
        return Set(ended.map(\.id))
    }

    /// Swaps each `ended` ask for its copy among the newest saved asks, matched by question, since
    /// history keeps no ticket. The cursor stays where earlier reads left it.
    mutating func replace(_ ended: Set<ChatAsk.ID>, with page: ChatPage) {
        let known = Set(asks.compactMap(\.entryID))
        var unclaimed = page.asks.filter { !known.contains($0.id) }
        asks.removeAll { ask in
            guard ended.contains(ask.id), let copy = unclaimed.firstIndex(where: { $0.text == ask.question })
            else { return false }
            unclaimed.remove(at: copy)
            return true
        }
        add(page.asks)
    }

    private mutating func add(_ saved: [HistoryItem]) {
        let known = Set(asks.compactMap(\.entryID))
        let added = saved.filter { !known.contains($0.id) }.map(ChatAsk.init(saved:))
        asks = (asks + added).enumerated()
            .sorted { ($0.element.created, $0.offset) < ($1.element.created, $1.offset) }
            .map(\.element)
    }

    mutating func countResult(on entry: UInt64) {
        guard let index = asks.firstIndex(where: { $0.entryID == entry }) else { return }
        asks[index].countResult()
    }

    mutating func named(_ key: ChatKey, by id: ChatAsk.ID) {
        guard self.key == nil, asks.contains(where: { $0.id == id }) else { return }
        self.key = key
    }

    mutating func started(_ id: ChatAsk.ID, ticket: UInt64) {
        guard let index = asks.firstIndex(where: { $0.id == id }) else { return }
        asks[index].started(ticket: ticket)
        let saved = asks[index].entryID.map(ChatAsk.ID.saved)
        // The pending and saved copies can both arrive before the ticket.
        asks.removeAll { $0.id == .pending(ticket) || $0.id == saved }
    }

    mutating func fail(_ id: ChatAsk.ID, _ message: String, announce: Bool) {
        guard let index = asks.firstIndex(where: { $0.id == id }) else { return }
        asks[index].fail(message, announce: announce)
    }

    /// `nil` is the stream going away, and every running ask's reply with it.
    mutating func apply(_ event: Aria_Daemon_V1_ChatEvent?) {
        for index in asks.indices { asks[index].apply(event) }
        dropSavedCopy(endedBy: event)
    }

    private mutating func dropSavedCopy(endedBy event: Aria_Daemon_V1_ChatEvent?) {
        guard let event, event.hasHistoryEntryID else { return }
        let entry = event.historyEntryID
        guard asks.contains(where: { $0.entryID == entry && $0.id != .saved(entry) }) else { return }
        asks.removeAll { $0.id == .saved(entry) }
    }
}

struct ChatAsk: Identifiable, Equatable {
    enum ID: Hashable {
        /// Read back from history, by its entry.
        case saved(UInt64)
        /// Asked here, numbered in the order asked.
        case live(Int)
        /// Listed by the daemon while it ran, by its ticket.
        case pending(UInt64)
    }

    enum State: Equatable {
        /// What the assistant is doing, such as “Thinking…”.
        case running(String)
        case replied(String)
        case failed(String, announce: Bool = true)
        /// The event stream went away while it ran, so its reply didn't come here.
        case lost

        /// What VoiceOver says once an ask ends this way.
        var announcement: String? {
            switch self {
            case .replied: "Reply ready"
            case .failed(let message, let announce): announce ? message : nil
            case .lost: ChatAsk.lost
            case .running: nil
            }
        }
    }

    static let quoteGone = "The words you asked about were deleted. Check the text, then ask again."
    static let lost = "Aria lost track of this question. Check the chat for a reply."
    static let unconfirmed = "Aria couldn’t confirm whether your question was sent. Check the chat for a reply."
    /// The daemon's limit on a quote, in UTF-8 bytes.
    static let quoteLimit = 128 * 1024
    private static let starting = "Starting…"
    static let failed = "Aria couldn’t get a reply. Ask again."

    let id: ID
    let question: String
    let created: Date
    private(set) var state: State
    /// The history entry it was saved as. `nil` while it runs, while history is off, or when the
    /// save failed.
    private(set) var entryID: UInt64?
    private(set) var resultCount = 0
    /// The history entry whose text this ask quoted, when it started a chat here.
    private(set) var quotedEntry: UInt64?
    /// The daemon refused its quote, so its chat has nothing to go on.
    var hasLostQuote: Bool {
        if case .failed(Self.quoteGone, _) = state { true } else { false }
    }
    private var follow = ChatFollow()
    private var lostWhileSending = false

    init(live number: Int, question: String, from entry: UInt64? = nil, created: Date = .now) {
        id = .live(number)
        self.question = question
        self.created = created
        quotedEntry = entry
        state = .running(Self.starting)
    }

    init(pending ask: Aria_Daemon_V1_PendingAsk) {
        id = .pending(ask.ticket)
        question = ask.text
        created = .now
        state = .running(Self.step(of: ask))
        _ = follow.started(ticket: ask.ticket)
    }

    init(saved entry: HistoryItem) {
        id = .saved(entry.id)
        question = entry.text
        created = entry.created
        state =
            if case .ask(reply: nil) = entry.kind {
                .failed(entry.message ?? Self.failed, announce: false)
            } else {
                .replied(entry.copyText)
            }
        entryID = entry.id
        resultCount = entry.resultCount
    }

    var ticket: UInt64? { follow.ticket }

    var isRunning: Bool {
        if case .running = state { true } else { false }
    }

    var isLost: Bool { state == .lost }

    var reply: String? {
        if case .replied(let text) = state { text } else { nil }
    }

    mutating func countResult() {
        resultCount += 1
    }

    mutating func started(ticket: UInt64) {
        for event in follow.started(ticket: ticket) { take(event) }
        if lostWhileSending && isRunning { state = .lost }
        lostWhileSending = false
    }

    mutating func goesOn(_ ask: Aria_Daemon_V1_PendingAsk) {
        guard isLost else { return }
        state = .running(Self.step(of: ask))
    }

    /// A lost ask fails too, since the failure is the answer the stream couldn't bring.
    mutating func fail(_ message: String, announce: Bool) {
        guard isRunning || isLost else { return }
        lostWhileSending = false
        state = .failed(message, announce: announce)
    }

    mutating func apply(_ event: Aria_Daemon_V1_ChatEvent?) {
        guard isRunning, !lostWhileSending else { return }
        guard let event else {
            // The daemon can still refuse the question after the stream disconnects.
            if ticket == nil { lostWhileSending = true } else { state = .lost }
            return
        }
        guard follow.admits(event) else { return }
        take(event)
    }

    private mutating func take(_ event: Aria_Daemon_V1_ChatEvent) {
        guard isRunning else { return }
        switch event.stage {
        case .working:
            state = .running(event.step.title(skill: event.skill))
        case .replied:
            state = .replied(event.text)
            entryID = event.hasHistoryEntryID ? event.historyEntryID : nil
        case .failed:
            state = .failed(Self.message(for: event.errorCode))
            entryID = event.hasHistoryEntryID ? event.historyEntryID : nil
        default:
            break
        }
    }

    /// The step a listed ask has reached is unknown until its next event.
    private static func step(of ask: Aria_Daemon_V1_PendingAsk) -> String {
        guard ask.running else { return starting }
        return Aria_Daemon_V1_ChatStep.unspecified.title(skill: "")
    }

    static func message(for code: Aria_Daemon_V1_ErrorCode) -> String {
        switch code {
        case .assistantSignedOut: "The assistant is signed out. Sign in, then ask again."
        case .assistantUnavailable: "The assistant isn’t installed. Choose one in Settings."
        case .assistantTimeout: "The assistant took too long to reply. Ask again."
        case .promptMissing: "This prompt or skill is no longer available. Choose another one."
        case .promptUnreadable: "Aria can’t read this prompt’s file. Check it in Settings."
        case .busy: "Aria is busy. Ask again in a moment."
        case .cancelled: "This question was stopped."
        case .historyMissing: quoteGone
        case .historyUnavailable: "Aria can’t open your history. Ask again later."
        default: failed
        }
    }
}
