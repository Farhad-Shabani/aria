import Combine
import Foundation

@MainActor
final class CallPageModel: ObservableObject {
    struct Effects {
        var results: (_ entry: UInt64) async throws -> [PromptResult]
        /// The chat's newest questions, oldest first.
        var chat: (ChatKey) async throws -> [HistoryItem]
    }

    /// `nil` while a session runs, when the live lines show.
    @Published private(set) var session: EndedSession?
    @Published private(set) var showsLiveLines = true
    @Published private var transcript: OpenTranscript?
    @Published private(set) var questions: [HistoryItem] = []
    let reader: TranscriptReader
    private let chats: TranscriptChats
    private let effects: Effects
    private var changes: Set<AnyCancellable> = []
    private var sessionChange: AnyCancellable?
    private var readingResults: Task<Void, Never>?
    private var readingChat: Task<Void, Never>?
    private var readChat: ChatKey?
    private var isLast = false

    init(chats: TranscriptChats, reader: TranscriptReader, effects: Effects) {
        self.chats = chats
        self.reader = reader
        self.effects = effects
        reader.objectWillChange.sink { [weak self] in self?.objectWillChange.send() }.store(in: &changes)
        reader.$transcript.map { $0 == nil }.removeDuplicates().receive(on: DispatchQueue.main)
            .sink { [weak self] _ in self?.followLines() }.store(in: &changes)
        // `objectWillChange` fires before the change, so this waits a turn to read it.
        chats.objectWillChange.receive(on: DispatchQueue.main).sink { [weak self] in self?.follow() }
            .store(in: &changes)
    }

    var tabs: TranscriptTabs { transcript?.tabs ?? TranscriptTabs() }

    /// `isLast` says that the live lines are still this session's. They stay until the final text
    /// can replace them, or until they are out of date.
    func show(_ session: EndedSession?, isLast: Bool) {
        if session?.id != self.session?.id {
            self.session = session
            sessionChange = session?.objectWillChange.sink { [weak self] in self?.objectWillChange.send() }
            transcript = nil
            questions = []
            readChat = nil
            readingResults?.cancel()
            readingChat?.cancel()
        }
        self.isLast = isLast
        reader.open(session?.id)
        followLines()
        follow()
    }

    private func followLines() {
        let showsLiveLines = prefersLiveLines
        if showsLiveLines != self.showsLiveLines { self.showsLiveLines = showsLiveLines }
    }

    private var prefersLiveLines: Bool {
        guard let session else { return true }
        guard isLast, session.entry == nil, !session.hasChanged else { return false }
        // A session that saved neither an entry nor lines has only these.
        return session.stage == .finishing || reader.transcript == nil
    }

    /// `nil` stands for any session.
    func transcriptChanged(of changed: String?) {
        reader.transcriptChanged(of: changed)
        if changed == nil || changed == session?.id { refresh() }
    }

    private func follow() {
        guard let session, let entry = session.entry?.id else { return }
        var transcript = transcript ?? OpenTranscript(entry: entry)
        let isNew = self.transcript == nil
        let hasEnded = transcript.follow(note: session.note?.title, hasChat: !questions.isEmpty)
        if transcript != self.transcript { self.transcript = transcript }
        if isNew || hasEnded { readResults(of: entry) }
        let chat = chats.chat(on: entry)
        if chat != readChat { read(chat) }
    }

    private func readResults(of entry: UInt64) {
        readingResults?.cancel()
        readingResults = Task {
            let results = try? await effects.results(entry)
            guard !Task.isCancelled else { return }
            transcript?.take(results: results)
        }
    }

    private func read(_ chat: ChatKey?) {
        readChat = chat
        readingChat?.cancel()
        readingChat = Task {
            var questions: [HistoryItem]? = []
            if let chat {
                do { questions = try await effects.chat(chat) } catch {
                    // Only a chat that is gone takes its questions along.
                    if error as? HistoryFailure != .missing { questions = nil }
                }
            }
            guard !Task.isCancelled else { return }
            if let questions { self.questions = questions }
            follow()
        }
    }

    func refresh() {
        guard let entry = session?.entry?.id else { return }
        readResults(of: entry)
        read(chats.chat(on: entry))
        Task { await chats.check(on: entry) }
    }

    func choose(_ tab: TranscriptTabs.Tab) { transcript?.tabs.choose(tab) }

    func step(by step: Int) {
        if let tab = tabs.tab(by: step) { choose(tab) }
    }

    var plainText: String { session?.entry?.text ?? "" }

    var text: String {
        switch tabs.current {
        case .note: ""
        case .result: tabs.result?.text ?? ""
        case .transcript: reader.lines(over: plainText)?.text() ?? session?.entry?.copyText ?? ""
        case .chat:
            questions.map { [$0.text, $0.reply].compactMap(\.self).joined(separator: "\n\n") }
                .joined(separator: "\n\n")
        }
    }

    /// Whether `text` holds anything, without putting it together.
    var hasText: Bool {
        switch tabs.current {
        case .note: false
        case .result: tabs.result != nil
        case .transcript:
            reader.lines(over: plainText).map { !$0.lines.isEmpty } ?? (session?.entry?.copyText.isEmpty == false)
        case .chat: !questions.isEmpty
        }
    }

    var duration: String? {
        reader.transcript.map { Duration.seconds($0.duration).lengthLabel }
    }
}

extension CallPageModel {
    convenience init(chats: TranscriptChats) {
        self.init(
            chats: chats, reader: .live(),
            effects: .init(
                results: HistoryClient.effects.thread,
                chat: { try await HistoryClient.chat($0, before: nil).asks }))
    }
}
