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
    @Published private(set) var selectedID: UInt64?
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
        refresh()
    }

    func dictationEnded() {
        if isOpen { refresh() }
    }

    func askSaved() {
        if isOpen { refresh() }
    }

    /// A Mac Audio session's entry appears as it starts and takes its excerpt as it ends.
    func systemTranscriptionChanged() {
        if isOpen { refresh() }
    }

    /// A filter set during a clear waits for the refresh that ends it.
    func filter(query: String, section: HistorySection?) {
        guard query != self.query || section != self.section else { return }
        let isTyping = section == self.section
        self.query = query
        self.section = section
        guard isOpen, !isClearing else { return }
        refresh(debounce: isTyping)
    }

    func waitForSearch(matching text: String) async -> Bool {
        // Saving a dictation or chat can replace the task without changing the query.
        while query == text, isLoading, !Task.isCancelled, let listTask {
            await listTask.value
        }
        return isOpen && !isClearing && query == text && results?.query == text && results?.section == section
    }

    private func invalidateResults() {
        results = nil
        next = nil
        select(nil)
    }

    func refresh(debounce: Bool = false, preservingError: Bool = false) {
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
                while let selectedID, !page.items.contains(where: { $0.id == selectedID }), let cursor = page.next {
                    guard generation == listGeneration, !Task.isCancelled else { return }
                    let following = try await effects.list(requestedQuery, requestedSection, cursor)
                    page.items.append(contentsOf: following.items)
                    page.next = following.next
                    page.warning = following.warning ?? page.warning
                }
                guard generation == listGeneration, !Task.isCancelled else { return }
                results = Results(query: requestedQuery, section: requestedSection, items: page.items)
                next = page.next
                notice = clearNotice ?? page.warning
                clearNotice = nil
                isLoading = false
                let id = selectedID.flatMap { id in items.contains { $0.id == id } ? id : nil }
                select(id ?? items.first?.id)
            } catch {
                guard generation == listGeneration, !Task.isCancelled else { return }
                invalidateResults()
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
                let page = try await effects.list(query, section, cursor)
                guard generation == listGeneration, !Task.isCancelled else { return }
                // History can change between pages, so a page can bring a chat already shown.
                let existing = Set(items.map(\.id))
                let chats = Set(items.compactMap(\.chat))
                results?.items.append(
                    contentsOf: page.items.filter { item in
                        !existing.contains(item.id) && !(item.chat.map(chats.contains) ?? false)
                    })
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

    func select(_ id: UInt64?) {
        guard !isClearing else { return }
        detailTask?.cancel()
        detailGeneration += 1
        let generation = detailGeneration
        if selectedID != id { forgetCopied() }
        // A refresh re-selects what is already open. Holding the loaded detail
        // there keeps the pane from blanking under someone mid-read.
        if selectedID != id { detail = nil }
        selectedID = id
        isLoadingDetail = id != nil && detail == nil
        guard let id else { return }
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
                    select(nil)
                }
            }
        }
    }

    func copy() {
        guard !isClearing, let detail else { return }
        put(detail.copyText)
    }

    /// `nil` when the results couldn't be read. `error` says why.
    func thread(of entry: UInt64) async -> [PromptResult]? {
        do {
            return try await effects.thread(entry)
        } catch {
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
                let renamed = try await effects.rename(id, title)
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
                if selectedID == entry.id { detail = recovered }
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error as? HistoryFailure ?? .failed
                if selectedID == entry.id { select(entry.id) }
            }
        }
    }

    func delete(_ id: UInt64, deleted: @escaping (_ wasSelected: Bool) -> Void = { _ in }) {
        guard !isClearing, deletingID == nil, regeneratingID != id else { return }
        deletingID = id
        deleteTask = Task {
            defer { deletingID = nil }
            do {
                try await effects.delete(id)
                guard !Task.isCancelled else { return }
                let index = items.firstIndex { $0.id == id }
                results?.items.removeAll { $0.id == id }
                let wasSelected = selectedID == id
                if wasSelected {
                    let neighbor = index.flatMap { items.isEmpty ? nil : items[min($0, items.count - 1)].id }
                    select(neighbor)
                }
                deleted(wasSelected)
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                self.error = error as? HistoryFailure ?? .failed
                if selectedID == id { select(id) }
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
                deleted()
                if let id = selectedID, row?.id == id { select(items.first?.id) }
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                // The daemon refuses as busy while an ask in the chat runs or waits.
                let failure = error as? HistoryFailure ?? .failed
                self.error = failure == .busy ? .chatReplying : failure
            }
        }
    }

    func clear() {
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
                invalidateResults()
                clearNotice =
                    result.isCleanupPending
                    ? "History cleared. Aria will finish removing some recordings later." : nil
                notice = clearNotice
                refresh()
            } catch {
                guard !Task.isCancelled else { return }
                isClearing = false
                self.error = error as? HistoryFailure ?? .clearUncertain
                refresh(preservingError: true)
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
