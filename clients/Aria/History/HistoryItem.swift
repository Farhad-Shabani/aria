import Foundation

/// One kind of saved item, which history can be narrowed to.
enum HistorySection: Equatable, Sendable, CaseIterable {
    case dictation, systemTranscription, chat

    var title: String {
        switch self {
        case .dictation: "Dictations"
        case .systemTranscription: "Transcriptions"
        case .chat: "Chats"
        }
    }

    /// Keep the full phrase searchable even when the label omits “history”.
    var searchName: String {
        switch self {
        case .dictation: "dictation history"
        case .systemTranscription: "transcription history"
        case .chat: "chat history"
        }
    }

    var symbol: Symbol {
        switch self {
        case .dictation: "mic"
        case .systemTranscription: "waveform"
        case .chat: "bubble.left"
        }
    }
}

struct HistoryItem: Identifiable, Equatable, Sendable {
    enum Audio: Equatable, Sendable {
        case available(until: Date)
        case unavailable
        case expired
    }

    enum Status: Equatable, Sendable {
        case success, transcriptionFailed, deliveryFailed, recovered, deletionPending

        var title: String {
            switch self {
            case .success: "Success"
            case .transcriptionFailed: "Couldn’t transcribe"
            case .deliveryFailed: "Couldn’t type"
            case .recovered: "Recovered"
            case .deletionPending: "Deletion pending"
            }
        }
    }

    enum RecordingIssue: Equatable, Sendable {
        case gap, truncated

        var message: String {
            switch self {
            case .gap: "Some speech may be missing."
            case .truncated: "Recording stopped early. Some speech may be missing."
            }
        }
    }

    enum Kind: Equatable, Sendable {
        case dictation(recordingIssue: RecordingIssue?)
        /// `text` is the transcript, or only its start when `read` isn't `.whole`.
        case systemTranscription(transcript: String, read: TranscriptRead?)
        case ask(reply: String?)

        var title: String {
            switch self {
            case .dictation: "Dictation"
            case .systemTranscription: "Transcript"
            case .ask: "Chat"
            }
        }

        var section: HistorySection {
            switch self {
            case .dictation: .dictation
            case .systemTranscription: .systemTranscription
            case .ask: .chat
            }
        }

        var symbol: Symbol { section.symbol }
    }

    enum TranscriptRead: Equatable, Sendable {
        case whole, truncated, unavailable
    }

    enum Source: Equatable, Sendable {
        case local, relay

        var title: String {
            switch self {
            case .local: "Dictation"
            case .relay: "iPhone or Apple Watch"
            }
        }
    }

    let id: UInt64
    /// A name someone gave it, shown in place of its text.
    var title: String?
    var kind: Kind = .dictation(recordingIssue: nil)
    var created: Date
    var duration: Double?
    var source: Source = .local
    /// The app a dictation went to, or what a call was in, such as “Google Meet”.
    var application: String?
    /// The folder it was made in, such as where a chat's assistant worked.
    var project: String?
    /// The chat the ask continued. `nil` for an ask in its folder's own chat.
    var chat: ChatKey?
    var text: String
    var isComplete = true
    /// How many prompt results its thread holds.
    var resultCount = 0
    var status: Status
    var message: String?
    var storageWarning: String?
    var audio: Audio = .unavailable
    var isRegenerating = false
    var canRegenerate = false
    /// The session to read the transcript's lines from. Only an opened entry has it.
    var sessionID: String?
    /// The newest chat about the transcript. Only an opened entry has it.
    var transcriptChat: ChatKey?

    var warning: String? {
        guard case .dictation(let issue?) = kind else { return storageWarning }
        guard let storageWarning else { return issue.message }
        return "\(issue.message) \(storageWarning)"
    }

    var preview: String { text.isEmpty ? status.title : text }
    var name: String { title ?? untitledName }
    /// Shows in a list until someone or Aria titles the entry.
    var untitledName: String { callTitle ?? preview }
    /// Heads the entry's page until then.
    var untitledHeading: String { callTitle ?? kind.title }
    var heading: String { title ?? untitledHeading }
    private var callTitle: String? { isTranscript ? application.map { SessionFlow.callTitle(for: $0) } : nil }
    var transcriptFile: URL? {
        if case .systemTranscription(let path, _) = kind { URL(filePath: path) } else { nil }
    }
    var isTranscript: Bool { if case .systemTranscription = kind { true } else { false } }
    /// Its file is gone or can't be read, so no prompt can run on it.
    var isTranscriptUnavailable: Bool {
        if case .systemTranscription(_, .unavailable) = kind { true } else { false }
    }
    /// The daemon's limit on a title, in UTF-8 bytes.
    static let titleLimit = 256

    var placeAndTime: String {
        let time = created.formatted(date: .abbreviated, time: .shortened)
        guard let place else { return time }
        return "\(place) · \(time)"
    }

    var facts: String {
        var parts: [String] = []
        if let elapsed { parts.append(elapsed) }
        let countsWords =
            switch kind {
            case .dictation: isComplete
            case .systemTranscription(_, let read): read == .whole
            case .ask: false
            }
        if countsWords, !text.isEmpty {
            parts.append("\(text.split(whereSeparator: \.isWhitespace).count) words")
        }
        return parts.joined(separator: " · ")
    }

    var reply: String? {
        if case .ask(let reply) = kind { reply } else { nil }
    }

    var copyText: String {
        if case .ask(let reply) = kind { reply ?? "" } else { text }
    }

    var canCopy: Bool { !copyText.isEmpty && status != .deletionPending }
    var canRename: Bool { status != .deletionPending }

    var origin: String {
        switch kind {
        case .dictation, .ask: place ?? kind.title
        case .systemTranscription: elapsed ?? kind.title
        }
    }

    private var place: String? {
        switch kind {
        case .dictation: application ?? source.title
        case .ask: project.map { URL(fileURLWithPath: $0).lastPathComponent }
        case .systemTranscription: nil
        }
    }

    private var elapsed: String? {
        duration.map { Duration.seconds($0.rounded()).lengthLabel }
    }

    var audioNote: String? {
        guard status == .transcriptionFailed else { return nil }
        return switch audio {
        case .available(let expiry):
            "Its recording is kept until \(expiry.formatted(date: .abbreviated, time: .shortened))."
        case .unavailable: "Its recording wasn’t kept."
        case .expired: "Its recording has expired."
        }
    }
}

struct HistoryDay: Equatable {
    let start: Date
    let items: [HistoryItem]

    static func title(for start: Date, calendar: Calendar = .current) -> String {
        if calendar.isDateInToday(start) { return "Today" }
        if calendar.isDateInYesterday(start) { return "Yesterday" }
        return start.formatted(date: .abbreviated, time: .omitted)
    }

    static func time(of date: Date) -> String {
        date.formatted(date: .omitted, time: .shortened)
    }

    /// Newest day first; items keep their order within a day.
    static func grouping(_ items: [HistoryItem], calendar: Calendar = .current) -> [HistoryDay] {
        Dictionary(grouping: items) { calendar.startOfDay(for: $0.created) }
            .sorted { $0.key > $1.key }
            .map { HistoryDay(start: $0.key, items: $0.value) }
    }
}

struct HistoryPage: Sendable {
    var items: [HistoryItem]
    var next: UInt64?
    var warning: String?

    /// History can change between the reads, so `later` can bring an entry or a chat already here.
    mutating func append(_ later: HistoryPage) {
        let ids = Set(items.map(\.id))
        let chats = Set(items.compactMap(\.chat))
        items += later.items.filter { item in
            !ids.contains(item.id) && !(item.chat.map(chats.contains) ?? false)
        }
        next = later.next
        warning = later.warning ?? warning
    }
}

/// A chat's saved asks, oldest first, and the cursor for older ones.
struct ChatPage: Sendable {
    var asks: [HistoryItem]
    var older: UInt64?
    /// The text the chat is about, when it started from one.
    var quote: String? = nil
    /// The entry of the transcript the chat is about.
    var transcript: UInt64? = nil
}

struct HistoryClearResult: Sendable {
    var deletedEntries: UInt64
    var isCleanupPending: Bool
}
