import Foundation

struct HistoryWork: Equatable {
    var isClearing = false
    var deletingID: UInt64?
    var regeneratingID: UInt64?

    func canRename(_ id: UInt64) -> Bool {
        !isClearing && deletingID != id
    }

    func canDelete(_ entry: HistoryItem) -> Bool {
        !isClearing && deletingID == nil && !entry.isRegenerating && regeneratingID != entry.id
    }

    func canRegenerate(_ entry: HistoryItem) -> Bool {
        entry.canRegenerate && !entry.isRegenerating && !isClearing && regeneratingID == nil
            && deletingID != entry.id
    }
}

@MainActor
final class HistoryState: ObservableObject {
    static let copiedNotice = "Copied"
    /// The daemon refuses a longer search (`ListHistoryRequest.query`).
    static let maximumQueryBytes = 256

    struct Effects {
        /// A query, the section to keep to (`nil` for all), and a cursor.
        var list: (String, HistorySection?, UInt64?) async throws -> HistoryPage
        var get: (UInt64) async throws -> HistoryItem
        /// An entry's prompt results, newest first.
        var thread: (UInt64) async throws -> [PromptResult]
        /// `nil` removes the title.
        var rename: (UInt64, String?) async throws -> HistoryItem
        /// Returns the chat under the name the daemon kept.
        var renameChat: (ChatKey, String) async throws -> ChatKey
        var delete: (UInt64) async throws -> Void
        /// Deletes every saved ask of a chat, and their prompt results.
        var deleteChat: (ChatKey) async throws -> Void
        var clear: () async throws -> HistoryClearResult
        var regenerate: (UInt64) async throws -> HistoryItem
        var copy: (String) -> Bool
        var waitForRegenerate: () async throws -> Void = { try await Task.sleep(for: .seconds(1)) }
    }

    struct Results: Equatable {
        let query: String
        let section: HistorySection?
        var items: [HistoryItem]

        var byDay: Self {
            Self(query: query, section: section, items: HistoryDay.grouping(items).flatMap(\.items))
        }
    }

    @Published private(set) var results: Results?
    var items: [HistoryItem] { results?.items ?? [] }
    /// The entry whose page shows. The list can leave it out, such as an older question of a chat.
    @Published private(set) var openedID: UInt64?
    @Published private(set) var detail: HistoryItem?
    @Published private(set) var isLoading = false
    @Published private(set) var isLoadingDetail = false
    @Published private(set) var error: HistoryFailure?
    @Published private(set) var notice: String?
    @Published private(set) var regeneratingID: UInt64?
    @Published private(set) var deletingID: UInt64?
    @Published private(set) var isClearing = false
    private(set) var query = ""
    /// Whether history shows, so a dictation ending refreshes only a list
    /// someone is looking at.
    private(set) var isOpen = false
    private var next: UInt64?
    private var listGeneration = 0
    private var detailGeneration = 0
    private var listTask: Task<Void, Never>?
    private var detailTask: Task<Void, Never>?
    private var regenerateTask: Task<Void, Never>?
    private var deleteTask: Task<Void, Never>?
    private var copyTask: Task<Void, Never>?
    private var renameTask: Task<Void, Never>?
    private var clearTask: Task<Void, Never>?
    private var clearNotice: String?
    private let effects: Effects

    init(effects: Effects) { self.effects = effects }

    var canClear: Bool {
        !isClearing && deletingID == nil && regeneratingID == nil
            && detail?.isRegenerating != true && !items.contains(where: \.isRegenerating)
    }

    /// `nil` lists every section.
    private(set) var section: HistorySection?

    func open(query: String = "", section: HistorySection? = nil) {
        isOpen = true
        self.query = query
        self.section = section
        load()
    }

    func dictationEnded() {
        if isOpen { refresh() }
    }

    func askSaved() {
        if isOpen { refresh() }
    }

    /// A transcription's entry appears when the session starts. Its excerpt comes when the session
    /// ends.
    func systemTranscriptionChanged() {
        if isOpen { refresh() }
    }

    /// A row can still show words that were deleted elsewhere.
    func transcriptChanged() {
        if isOpen, deletingID == nil { refresh(preservingError: true) }
    }

    /// A filter set during a clear waits for the refresh that ends it.
    func filter(query: String, section: HistorySection?) {
        guard query != self.query || section != self.section else { return }
        let isTyping = section == self.section
        self.query = query
        self.section = section
        guard isOpen, !isClearing else { return }
        load(debounce: isTyping)
    }

    func waitForSearch(matching text: String) async -> Bool {
        // Saving a dictation or chat can replace the task without changing the query.
        while query == text, isLoading, !Task.isCancelled, let listTask {
            await listTask.value
        }
        return isOpen && !isClearing && query == text && results?.query == text && results?.section == section
    }

    /// Reads the list again as far down as it shows, so every row keeps its place.
    func refresh(preservingError: Bool = false) {
        let isSameList = results?.query == query && results?.section == section
        load(downTo: isSameList ? items.map(\.id).min() : nil, preservingError: preservingError)
    }

    private func load(downTo oldest: UInt64? = nil, debounce: Bool = false, preservingError: Bool = false) {
        guard !isClearing else { return }
        listTask?.cancel()
        listGeneration += 1
        let generation = listGeneration
        let requestedQuery = query
        let requestedSection = section
        isLoading = true
        if !preservingError && error != .clearUncertain { error = nil }
        listTask = Task {
            do {
                guard requestedQuery.utf8.count <= Self.maximumQueryBytes else { throw HistoryFailure.queryTooLong }
                if debounce { try await Task.sleep(for: .milliseconds(250)) }
                var page = try await effects.list(requestedQuery, requestedSection, nil)
                while let oldest, let cursor = page.next, cursor > oldest {
                    guard generation == listGeneration, !Task.isCancelled else { return }
                    page.append(try await effects.list(requestedQuery, requestedSection, cursor))
                }
                guard generation == listGeneration, !Task.isCancelled else { return }
                results = Results(query: requestedQuery, section: requestedSection, items: page.items)
                next = page.next
                notice = clearNotice ?? page.warning
                clearNotice = nil
                isLoading = false
                if let openedID { openEntry(openedID) }
            } catch {
                guard generation == listGeneration, !Task.isCancelled else { return }
                results = nil
                next = nil
                isLoading = false
                self.error = error as? HistoryFailure ?? .failed
            }
        }
    }

    func loadMore(after id: UInt64) {
        guard !isClearing, id == items.last?.id, let cursor = next, !isLoading else { return }
        let generation = listGeneration
        isLoading = true
        listTask = Task {
            do {
                let later = try await effects.list(query, section, cursor)
                guard generation == listGeneration, !Task.isCancelled else { return }
                var page = HistoryPage(items: items)
                page.append(later)
                results?.items = page.items
                next = page.next
                notice = page.warning
                isLoading = false
            } catch {
                guard generation == listGeneration, !Task.isCancelled else { return }
                isLoading = false
                self.error = error as? HistoryFailure ?? .failed
            }
        }
    }

    func openEntry(_ id: UInt64) {
        guard !isClearing else { return }
        if openedID != id { closeEntry() }
        openedID = id
        detailTask?.cancel()
        detailGeneration += 1
        let generation = detailGeneration
        // A refresh opens what is already open. Holding the loaded detail there keeps the page
        // from blanking under someone mid-read.
        isLoadingDetail = detail == nil
        detailTask = Task {
            do {
                while generation == detailGeneration, !Task.isCancelled {
                    let entry = try await effects.get(id)
                    guard generation == detailGeneration, !Task.isCancelled else { return }
                    detail = entry
                    if let index = items.firstIndex(where: { $0.id == id }) {
                        results?.items[index] = entry
                    }
                    isLoadingDetail = false
                    guard entry.isRegenerating else { return }
                    try await effects.waitForRegenerate()
                }
            } catch {
                guard generation == detailGeneration, !Task.isCancelled else { return }
                isLoadingDetail = false
                let failure = error as? HistoryFailure ?? .failed
                self.error = failure
                // History removed it since the list loaded, as it does once the transcript file is gone.
                if failure == .missing {
                    results?.items.removeAll { $0.id == id }
                    closeEntry()
                }
            }
        }
    }

    func closeEntry() {
        guard openedID != nil else { return }
        detailTask?.cancel()
        detailGeneration += 1
        forgetCopied()
        openedID = nil
        detail = nil
        isLoadingDetail = false
    }

    func copy() {
        guard !isClearing, let detail else { return }
        put(detail.copyText)
    }

    /// `nil` when it couldn't be read.
    func entry(_ id: UInt64) async -> HistoryItem? { try? await effects.get(id) }

    /// `nil` when the results couldn't be read. `error` says why, unless the read was cancelled.
    func thread(of entry: UInt64) async -> [PromptResult]? {
        do {
            return try await effects.thread(entry)
        } catch {
            guard !Task.isCancelled else { return nil }
            self.error = error as? HistoryFailure ?? .failed
            return nil
        }
    }

    /// Copies text the caller already holds, such as a prompt result.
    func copy(text: String) {
        guard !isClearing else { return }
        put(text)
    }

    /// `nil` when the entry couldn't be read. `error` says why.
    func typingText(of id: UInt64) async -> String? {
        do {
            return try await effects.get(id).copyText
        } catch {
            guard !Task.isCancelled else { return nil }
            self.error = error as? HistoryFailure ?? .failed
            return nil
        }
    }

    func refuseTyping() {
        error = .tooLongToType
    }

    /// Copies an entry from its row, which holds only the start of its text.
    func copy(_ id: UInt64) {
        guard !isClearing else { return }
        copyTask?.cancel()
        copyTask = Task {
            do {
                let entry = try await effects.get(id)
                guard !Task.isCancelled, !isClearing else { return }
                put(entry.copyText)
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error as? HistoryFailure ?? .failed
            }
        }
    }

    func rename(_ id: UInt64, to name: String) {
        guard work.canRename(id) else { return }
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed.utf8.count <= HistoryItem.titleLimit else {
            error = .nameTooLong
            return
        }
        error = nil
        let title = trimmed.isEmpty ? nil : trimmed
        guard (items.first { $0.id == id } ?? detail)?.title != title else { return }
        renameTask?.cancel()
        renameTask = Task {
            do {
                var renamed = try await effects.rename(id, title)
                // The reply to a rename leaves these out.
                if detail?.id == id {
                    renamed.sessionID = detail?.sessionID
                    renamed.transcriptChat = detail?.transcriptChat
                }
                guard !Task.isCancelled else { return }
                if let index = items.firstIndex(where: { $0.id == id }) { results?.items[index] = renamed }
                if detail?.id == id { detail = renamed }
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error as? HistoryFailure ?? .failed
            }
        }
    }

    func renameChat(
        _ chat: ChatKey, to name: String, renamed: @escaping (ChatKey) -> Void = { _ in }
    ) {
        guard !isClearing else { return }
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed != chat.name else { return }
        guard trimmed.utf8.count <= ChatKey.nameLimit else {
            error = .nameTooLong
            return
        }
        error = nil
        renameTask?.cancel()
        renameTask = Task {
            do {
                let key = try await effects.renameChat(chat, trimmed)
                guard !Task.isCancelled else { return }
                for index in items.indices where items[index].chat == chat {
                    results?.items[index].chat = key
                }
                if detail?.transcriptChat == chat { detail?.transcriptChat = key }
                renamed(key)
            } catch {
                guard !Task.isCancelled else { return }
                // The daemon refuses as busy while an ask under either name runs or waits.
                let failure = error as? HistoryFailure ?? .failed
                self.error = failure == .busy ? .chatRenameReplying : failure
            }
        }
    }

    var work: HistoryWork {
        HistoryWork(isClearing: isClearing, deletingID: deletingID, regeneratingID: regeneratingID)
    }

    /// A copy's notice or failure belongs to the row it was shown on.
    func forgetCopied() {
        if notice == Self.copiedNotice { notice = nil }
        if error == .copyFailed { error = nil }
    }

    private func put(_ text: String) {
        guard !text.isEmpty else { return }
        forgetCopied()
        if effects.copy(text) { notice = Self.copiedNotice } else { error = .copyFailed }
    }

    func regenerate() {
        guard let entry = detail, work.canRegenerate(entry) else { return }
        regeneratingID = entry.id
        notice = nil
        regenerateTask = Task {
            defer { regeneratingID = nil }
            do {
                let recovered = try await effects.regenerate(entry.id)
                guard !Task.isCancelled else { return }
                if let index = items.firstIndex(where: { $0.id == entry.id }) {
                    results?.items[index] = recovered
                }
                if openedID == entry.id { detail = recovered }
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error as? HistoryFailure ?? .failed
                if openedID == entry.id { openEntry(entry.id) }
            }
        }
    }

    /// `ended` runs after the call, with why it failed. It doesn't run once history closes.
    func delete(_ id: UInt64, ended: @escaping (HistoryFailure?) -> Void = { _ in }) {
        guard !isClearing, deletingID == nil, regeneratingID != id else { return }
        deletingID = id
        deleteTask = Task {
            defer { deletingID = nil }
            do {
                try await effects.delete(id)
                guard !Task.isCancelled else { return }
                results?.items.removeAll { $0.id == id }
                if openedID == id { closeEntry() }
                ended(nil)
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                let failure = error as? HistoryFailure ?? .failed
                self.error = failure
                if openedID == id { openEntry(id) }
                ended(failure)
            }
        }
    }

    func deleteChat(_ chat: ChatKey, deleted: @escaping () -> Void = {}) {
        let row = items.first { $0.chat == chat }
        guard !isClearing, deletingID == nil, row.map(work.canDelete) ?? true else { return }
        deletingID = row?.id
        deleteTask = Task {
            defer { deletingID = nil }
            do {
                try await effects.deleteChat(chat)
                guard !Task.isCancelled else { return }
                results?.items.removeAll { $0.chat == chat }
                if detail?.chat == chat { closeEntry() }
                if detail?.transcriptChat == chat { detail?.transcriptChat = nil }
                deleted()
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                // The daemon refuses as busy while an ask in the chat runs or waits.
                let failure = error as? HistoryFailure ?? .failed
                self.error = failure == .busy ? .chatReplying : failure
            }
        }
    }

    /// `ended` runs after the call, also when it failed, since it may still have deleted some. It
    /// doesn't run once history closes.
    func clear(ended: @escaping () -> Void = {}) {
        guard canClear else { return }
        isClearing = true
        listGeneration += 1
        detailGeneration += 1
        listTask?.cancel()
        detailTask?.cancel()
        copyTask?.cancel()
        renameTask?.cancel()
        isLoading = false
        isLoadingDetail = false
        error = nil
        notice = nil
        clearNotice = nil
        clearTask = Task {
            do {
                let result = try await effects.clear()
                guard !Task.isCancelled else { return }
                isClearing = false
                results = nil
                next = nil
                closeEntry()
                clearNotice =
                    result.isCleanupPending
                    ? "History cleared. Aria will finish removing some recordings later." : nil
                notice = clearNotice
                refresh()
                ended()
            } catch {
                guard !Task.isCancelled else { return }
                isClearing = false
                let failure = error as? HistoryFailure ?? .clearUncertain
                // Clear isn't offered during a call or a retry, so a chat's reply is in the way.
                self.error = failure == .busy ? .clearReplying : failure
                refresh(preservingError: true)
                ended()
            }
        }
    }

    func close() {
        isOpen = false
        listGeneration += 1
        detailGeneration += 1
        listTask?.cancel()
        detailTask?.cancel()
        regenerateTask?.cancel()
        deleteTask?.cancel()
        copyTask?.cancel()
        renameTask?.cancel()
        clearTask?.cancel()
        if isClearing { error = .clearUncertain }
        isClearing = false
        isLoading = false
        isLoadingDetail = false
    }
}
