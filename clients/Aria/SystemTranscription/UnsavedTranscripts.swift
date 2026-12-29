import CryptoKit
import Foundation
import Synchronization
import os

private let log = Logger(subsystem: "io.github.farhad-shabani.aria", category: "UnsavedTranscripts")

/// A transcript that no history entry names.
struct UnsavedTranscript: Equatable, Sendable {
    /// The file's name, which the daemon's Read and Discard take.
    let name: String
    let path: URL
    let startedAt: Date
    /// How long the session wrote to it.
    let duration: TimeInterval
    /// `nil` when Aria has no more of it than the file, so nothing improves it.
    var sessionID: String?
}

struct UnsavedTranscriptList: Sendable {
    var transcripts: [UnsavedTranscript]
    /// While history is full, new sessions run unsaved.
    var isHistoryFull: Bool
    var unsavedDir: URL
    /// Oldest first. `nil` when Aria's storage can't open, so there may be some that aren't listed.
    var sessions: [SavedSession]?
    var matching: Set<String> = []
}

/// Tells whether the file at a place is still the one the person agreed to replace.
struct FileMark: Equatable, Sendable {
    private let number: UInt64
    private let size: UInt64
    private let changed: Date

    /// `nil` when there is no file.
    init?(at place: URL) {
        guard let file = try? FileManager.default.attributesOfItem(atPath: place.path(percentEncoded: false)),
            let number = file[.systemFileNumber] as? UInt64, let size = file[.size] as? UInt64,
            let changed = file[.modificationDate] as? Date
        else { return nil }
        self.number = number
        self.size = size
        self.changed = changed
    }
}

/// What a copy may replace. It gets a free name beside anything else.
enum Replacement: Equatable, Sendable {
    /// The person just chose the place, and the save panel asked about a file there.
    case anything
    case only(FileMark?)
}

struct WaitingSave: Equatable {
    let sessionID: String?
    let destination: URL
    /// The file that was there when the person chose the place.
    let replaced: FileMark?
}

struct UnsavedMatches: Equatable {
    var query = ""
    var names: Set<String> = []
}

/// An unsaved transcript's text, as the daemon reads it.
enum UnsavedTranscriptText: Equatable, Sendable {
    case whole(String)
    /// The first MiB, ending on a whole character.
    case truncated(String)
    /// Gone, or not readable.
    case unreadable
    /// Aria isn’t running, so nothing read it.
    case unavailable
}

@MainActor
final class UnsavedTranscripts: ObservableObject {
    nonisolated static let title = "Unsaved Transcript"
    nonisolated static let historyFullNotice = "History is full. Delete transcripts so new ones go to history."
    nonisolated static let goneNotice = "This transcript is no longer there. Aria updated the list."
    nonisolated static let sessionGoneNotice = "This transcription is no longer there. Aria updated the list."
    nonisolated static let busyNotice = "Aria is busy with another transcription. Try again when it’s done."

    struct Effects {
        /// An empty `query` looks for nothing.
        var list: (_ seenDeadlines: [String], _ query: String) async throws -> UnsavedTranscriptList
        /// `copied` is what `export` returned, for a transcript that was saved elsewhere first.
        var discard: (_ transcript: UnsavedTranscript, _ copied: Data?) async throws -> Void
        var read: (UnsavedTranscript) async throws -> UnsavedTranscriptText
        /// Writes a copy of the transcript at the destination, and returns the copy's SHA-256.
        var export: (_ transcript: UnsavedTranscript, _ destination: URL, _ replacing: Replacement) async throws -> Data
        /// Returns once the daemon starts. The list shows when it is done.
        var finish: (SavedSession) async throws -> Void
        var restore: (SavedSession) async throws -> Void
        var finalPass: (_ sessionID: String) async throws -> SessionTranscript.FinalPass
        /// Returns once the final pass is queued.
        var retryFinalPass: (SavedSession) async throws -> Void
        var delete: (SavedSession) async throws -> Void
    }

    /// Oldest first, as the daemon lists them.
    @Published private(set) var transcripts: [UnsavedTranscript] = []
    /// Oldest first, as the daemon lists them.
    @Published private(set) var sessions: [SavedSession] = []
    @Published private(set) var isHistoryFull = false
    @Published private(set) var matches = UnsavedMatches()
    /// What to save once its text is final, by the transcript's name.
    @Published private(set) var waitingSaves: [String: WaitingSave] = [:]
    /// Waited to be saved, but Aria couldn't improve them. Saving would delete the audio that Try
    /// Again needs.
    @Published private(set) var unimproved: Set<String> = []
    var deferredSaveFailed: (UnsavedTranscript, String) -> Void = { _, _ in }
    private static let improvementFailure = "not saved, couldn’t improve"
    private var isSavingReady = false
    private var needsSaveCheck = false
    private var query = ""
    private var searching: Task<Void, Never>?
    /// Why the last change or read failed.
    private(set) var error: String? {
        get { failure?.message }
        set { failure = newValue.map { ($0, nil) } }
    }
    /// Showing “Aria saved a copy” on the wrong transcript could lead someone to discard their only copy.
    @Published private var failure: (message: String, transcript: String?)?
    /// Why the last list failed, so the person knows a transcript may be missing from it.
    @Published private(set) var listFailure: String?
    /// One change at a time.
    @Published private(set) var isChanging = false
    /// Interrupted sessions Aria already tried to finish by itself, so it doesn't try again.
    private var attempted: Set<String> = []
    /// The daemon finishes nothing while a session records.
    var isRecording: @MainActor () -> Bool = { false }
    private var following: Task<Void, Never>?
    /// By session ID. The daemon already knows the reported ones.
    private var unreportedDeadlines: [String: Date] = [:]
    private var reportedDeadlines: [String: Date] = [:]
    private var reporting: Task<Void, Never>?
    /// Goes up with every change to the list, so a list read that finishes after a newer change is dropped.
    private var listChanges = 0
    private let effects: Effects
    private let finishingInterval: Duration
    private let searchDelay: Duration

    init(
        effects: Effects, finishingInterval: Duration = .seconds(2), searchDelay: Duration = .milliseconds(250)
    ) {
        self.effects = effects
        self.finishingInterval = finishingInterval
        self.searchDelay = searchDelay
    }

    convenience init(events: DaemonEvents) {
        self.init(effects: .live)
        events.onStreamOpened { [weak self] in self?.spawnRefresh() }
        events.onSystemTranscription { [weak self] event in self?.handle(event) }
        events.onSessionTranscript { [weak self] _ in self?.spawnRefresh() }
    }

    /// A session that ends can leave an unsaved transcript or an interrupted session.
    func handle(_ event: Aria_Daemon_V1_SystemTranscriptionEvent?) {
        guard let event, [.stopped, .failed].contains(event.stage) else { return }
        spawnRefresh()
    }

    /// Waits until the person stops typing. `matches` then gets the answer.
    func search(_ text: String) {
        // The daemon refuses a longer query, and then sends no list.
        let text = text.utf8.count <= HistoryState.maximumQueryBytes ? text : ""
        guard text != query else { return }
        query = text
        searching?.cancel()
        guard !text.isEmpty else { return }
        searching = Task {
            try? await Task.sleep(for: searchDelay)
            // Cancels only the wait. A list that already began may be the only one with news.
            if !Task.isCancelled { spawnRefresh() }
        }
    }

    func spawnRefresh() {
        Task { await refresh() }
    }

    var isFinishing: Bool { sessions.contains(where: \.isFinishing) }

    /// Lists again until no session is being finished. A list that fails ends this, and the next
    /// stream starts it again.
    private func followFinishing() {
        guard following == nil, isFinishing else { return }
        following = Task { [weak self, finishingInterval] in
            while self?.isFinishing == true, self?.listFailure == nil {
                try? await Task.sleep(for: finishingInterval)
                await self?.refresh()
            }
            self?.following = nil
        }
    }

    /// Finishes interrupted sessions without asking. One that fails waits in the list for the
    /// person.
    private func finishInterrupted() async {
        guard !isRecording(), !isFinishing, !isChanging,
            let session = sessions.first(where: { $0.state == .interrupted && !attempted.contains($0.id) })
        else { return }
        attempted.insert(session.id)
        isChanging = true
        defer { endChange() }
        do {
            try await effects.finish(session)
            change(session.id) { $0.state = .finishing }
        } catch {
            log.error("Finishing an interrupted session failed: \(String(describing: error), privacy: .private)")
            let failure = error as? DaemonFailure
            if failure == .refused(.busy) || failure?.isOffline == true {
                // The daemon never began it, so a later list tries again.
                attempted.remove(session.id)
            } else {
                change(session.id) { $0.hasFinishFailed = true }
            }
        }
    }

    private func change(_ id: String, _ change: (inout SavedSession) -> Void) {
        listChanges += 1
        if let index = sessions.firstIndex(where: { $0.id == id }) { change(&sessions[index]) }
    }

    /// The person has the session's deadline on screen. The daemon deletes an interrupted session's
    /// audio only a day after that.
    func sawDeadline(of session: SavedSession) {
        guard session.showsDeadline, let deadline = session.audioDeadline,
            reportedDeadlines[session.id] != deadline, unreportedDeadlines[session.id] != deadline
        else { return }
        unreportedDeadlines[session.id] = deadline
        guard reporting == nil else { return }
        // Runs after all the rows that appear together, so one list reports them all.
        reporting = Task {
            defer { reporting = nil }
            var before: [String: Date]
            repeat {
                before = unreportedDeadlines
                await refresh()
            } while !unreportedDeadlines.isEmpty && unreportedDeadlines != before
        }
    }

    /// A read that fails leaves the list as it was, and `listFailure` says so.
    func refresh() async {
        listChanges += 1
        let change = listChanges
        let seen = unreportedDeadlines
        let query = query
        guard await list(change: change, seen: seen, query: query) else { return }
        // A page that goes away cancels its own refresh, but must not cancel this.
        await Task {
            await saveReady()
            await finishInterrupted()
        }.value
        followFinishing()
    }

    /// Returns `false` when the list failed, or when a newer change made it stale.
    private func list(change: Int, seen: [String: Date], query: String) async -> Bool {
        do {
            let list = try await effects.list(seen.keys.sorted(), query)
            reportedDeadlines.merge(seen) { $1 }
            unreportedDeadlines = unreportedDeadlines.filter { seen[$0.key] != $0.value }
            guard change == listChanges else { return false }
            if let listed = list.sessions {
                sessions = listed.map { session in
                    var session = session
                    // Aria already tried to finish this one.
                    if attempted.contains(session.id) { session.hasFinishFailed = true }
                    return session
                }
            }
            transcripts = list.transcripts
            for name in unimproved where !transcripts.contains(where: { $0.name == name }) { unimproved.remove(name) }
            for (name, waiting) in waitingSaves {
                if let transcript = transcripts.first(where: { $0.name == name }) {
                    if transcript.sessionID == nil || transcript.sessionID == waiting.sessionID { continue }
                } else if sessions.contains(where: { $0.id == waiting.sessionID && $0.isFinishing }) {
                    // Until the daemon publishes the final text, it lists the session instead of its file.
                    continue
                }
                waitingSaves[name] = nil
            }
            needsSaveCheck = !waitingSaves.isEmpty
            if query == self.query { matches = UnsavedMatches(query: query, names: list.matching) }
            isHistoryFull = list.isHistoryFull
            listFailure = nil
            return true
        } catch {
            // A page that left mid-list cancelled it, which is no failure.
            guard change == listChanges, !Task.isCancelled else { return false }
            log.error("Listing unsaved transcripts failed: \(String(describing: error), privacy: .private)")
            listFailure = Self.message(for: error, otherwise: "Aria couldn’t list your unsaved transcripts. Try again.")
            return false
        }
    }

    /// `false` when Aria can't tell.
    func isImproving(_ transcript: UnsavedTranscript) async -> Bool {
        guard let sessionID = transcript.sessionID else { return false }
        return (try? await effects.finalPass(sessionID).isPending) ?? false
    }

    /// Aria keeps this in memory only. The transcript stays in the list until it is saved.
    func saveWhenReady(_ transcript: UnsavedTranscript, to destination: URL) {
        waitingSaves[transcript.name] = nil
        unimproved.remove(transcript.name)
        let taken = Set(waitingSaves.values.map { Self.place($0.destination) })
        var place = destination
        var number = 1
        // Two transcripts must not end up in one file.
        while taken.contains(Self.place(place)) || number > 1 && FileMark(at: place) != nil {
            number += 1
            place = Self.copy(number, of: destination)
        }
        waitingSaves[transcript.name] = WaitingSave(
            sessionID: transcript.sessionID, destination: place, replaced: FileMark(at: place))
        spawnRefresh()
    }

    func saveNote(on transcript: UnsavedTranscript) -> String? {
        if waitingSaves[transcript.name] != nil { return "saves when ready" }
        return unimproved.contains(transcript.name) ? Self.improvementFailure : nil
    }

    /// Most disks take “Call.txt” and “call.txt” for one file.
    private static func place(_ file: URL) -> String {
        file.standardizedFileURL.path(percentEncoded: false).lowercased()
    }

    /// “Call 2.txt” for the second copy of “Call.txt”.
    nonisolated fileprivate static func copy(_ number: Int, of file: URL) -> URL {
        let name = "\(file.deletingPathExtension().lastPathComponent) \(number)"
        let copy = file.deletingLastPathComponent().appending(path: name, directoryHint: .notDirectory)
        return file.pathExtension.isEmpty ? copy : copy.appendingPathExtension(file.pathExtension)
    }

    /// Runs with every new list, since the daemon tells when a transcript changed.
    private func saveReady() async {
        guard !isSavingReady else { return }
        isSavingReady = true
        defer { isSavingReady = false }
        while needsSaveCheck, !isChanging {
            needsSaveCheck = false
            for (name, waiting) in waitingSaves {
                guard waitingSaves[name] == waiting,
                    let transcript = transcripts.first(where: { $0.name == name }),
                    let sessionID = transcript.sessionID, sessionID == waiting.sessionID
                else { continue }
                let finalPass = try? await effects.finalPass(sessionID)
                if isChanging {
                    needsSaveCheck = true
                    return
                }
                guard waitingSaves[name] == waiting, let finalPass, !finalPass.isPending,
                    !needsSaveCheck || transcripts.contains(where: { $0.name == name && $0.sessionID == sessionID })
                else { continue }
                waitingSaves[name] = nil
                guard finalPass != .failed else {
                    unimproved.insert(name)
                    deferredSaveFailed(transcript, Self.improvementFailure)
                    continue
                }
                isChanging = true
                defer { endChange() }
                let saved = await copyAndDiscard(
                    transcript, to: waiting.destination, replacing: .only(waiting.replaced))
                if !saved, let message = error(on: transcript) { deferredSaveFailed(transcript, message) }
            }
        }
    }

    /// Copies the transcript to `destination`, then discards it. Returns whether it was discarded.
    @discardableResult
    func save(
        _ transcript: UnsavedTranscript, to destination: URL, replacing: Replacement = .anything
    ) async -> Bool {
        guard begin() else {
            fail(transcript, Self.busyNotice)
            return false
        }
        defer { endChange() }
        return await copyAndDiscard(transcript, to: destination, replacing: replacing)
    }

    private func copyAndDiscard(
        _ transcript: UnsavedTranscript, to destination: URL, replacing: Replacement
    ) async -> Bool {
        let copied: Data
        do {
            copied = try await effects.export(transcript, destination, replacing)
        } catch {
            log.error("Exporting an unsaved transcript failed: \(String(describing: error), privacy: .private)")
            if Self.isGone(error) {
                showGone(transcript)
                return false
            }
            let message =
                switch error as? DaemonFailure {
                case .refused(.invalidRequest): "Aria uses that file for its own transcripts. Choose another place."
                case .refused(.busy): "Aria is writing to that file now. Choose another place."
                case .refused(.historyUnavailable): "Aria can’t save this transcript right now. Try again later."
                default:
                    Self.message(
                        for: error, otherwise: "Aria couldn’t save the transcript there. Choose another place.")
                }
            fail(transcript, message)
            return false
        }
        do {
            try await effects.discard(transcript, copied)
        } catch {
            log.error("Discarding a copied transcript failed: \(String(describing: error), privacy: .private)")
            if Self.isGone(error) {
                fail(transcript, "Aria saved a copy. This transcript changed since, so Aria left it.")
                spawnRefresh()
                return false
            }
            if case .refused(.historyUnavailable) = error as? DaemonFailure {
                fail(transcript, "Aria saved a copy. Click **Discard** to remove this one once history opens.")
                return false
            }
            // The copy exists whatever the discard failure, so the message says that first.
            let offline = (error as? DaemonFailure)?.isOffline == true ? " \(DaemonFailure.offlineMessage)" : ""
            fail(
                transcript, "Aria saved a copy but couldn’t remove this one. Click **Discard** to remove it.\(offline)")
            return false
        }
        remove(transcript)
        return true
    }

    /// `nil` when the page that asked has left.
    func text(of transcript: UnsavedTranscript) async -> UnsavedTranscriptText? {
        do {
            return try await effects.read(transcript)
        } catch {
            guard !Task.isCancelled else { return nil }
            log.error("Reading an unsaved transcript failed: \(String(describing: error), privacy: .private)")
            if (error as? DaemonFailure)?.isOffline == true { return .unavailable }
            if Self.isGone(error) { showGone(transcript) }
            return .unreadable
        }
    }

    /// Returns whether it was discarded. `error` says why not.
    @discardableResult
    func discard(_ transcript: UnsavedTranscript) async -> Bool {
        guard begin() else {
            fail(transcript, "Aria is still saving this transcript. Try again when it’s done.")
            return false
        }
        defer { endChange() }
        do {
            try await effects.discard(transcript, nil)
        } catch {
            log.error("Discarding an unsaved transcript failed: \(String(describing: error), privacy: .private)")
            if case .refused(.historyUnavailable) = error as? DaemonFailure {
                fail(transcript, "Aria can’t discard this transcript until history opens. Try again later.")
            } else if Self.isGone(error) {
                showGone(transcript)
            } else {
                fail(
                    transcript, Self.message(for: error, otherwise: "Aria couldn’t discard the transcript. Try again."))
            }
            return false
        }
        remove(transcript)
        return true
    }

    @discardableResult
    func finish(_ session: SavedSession) async -> Bool {
        guard beginSessionChange() else { return false }
        defer { endChange() }
        do {
            try await effects.finish(session)
        } catch {
            show(error, from: .finish)
            return false
        }
        change(session.id) { $0.state = .finishing }
        followFinishing()
        return true
    }

    @discardableResult
    func retryFinalPass(_ session: SavedSession) async -> Bool {
        guard beginSessionChange() else { return false }
        defer { endChange() }
        do {
            try await effects.retryFinalPass(session)
        } catch {
            show(error, from: .finalPass)
            return false
        }
        remove(sessions: [session.id])
        return true
    }

    @discardableResult
    func restore(_ session: SavedSession) async -> Bool {
        guard beginSessionChange() else { return false }
        defer { endChange() }
        do {
            try await effects.restore(session)
        } catch {
            show(error, from: .restore)
            return false
        }
        remove(sessions: [session.id])
        return true
    }

    /// One that fails stays listed. The rest are still restored, unless the daemon is gone.
    @discardableResult
    func restoreAll() async -> Bool {
        guard beginSessionChange() else { return false }
        defer { endChange() }
        var settled: Set<String> = []
        var failure: Error?
        for session in sessions where session.state == .missing {
            do {
                try await effects.restore(session)
                settled.insert(session.id)
            } catch {
                if Self.isGone(error) {
                    settled.insert(session.id)
                    continue
                }
                failure = error
                if (error as? DaemonFailure)?.isOffline == true { break }
            }
        }
        remove(sessions: settled)
        if let failure { show(failure, from: .restoreAll) }
        return failure == nil
    }

    /// Deletes its audio and its transcript.
    @discardableResult
    func delete(_ session: SavedSession) async -> Bool {
        guard beginSessionChange() else { return false }
        defer { endChange() }
        do {
            try await effects.delete(session)
        } catch {
            show(error, from: .delete)
            return false
        }
        for (name, waiting) in waitingSaves where waiting.sessionID == session.id { waitingSaves[name] = nil }
        remove(sessions: [session.id])
        return true
    }

    func error(on transcript: UnsavedTranscript) -> String? {
        failure?.transcript == transcript.name ? error : nil
    }

    private func fail(_ transcript: UnsavedTranscript, _ message: String) { failure = (message, transcript.name) }

    func clearError() {
        if error != nil { error = nil }
    }

    private func begin() -> Bool {
        guard !isChanging else { return false }
        isChanging = true
        error = nil
        return true
    }

    private func endChange() {
        isChanging = false
        if needsSaveCheck && !isSavingReady { Task { await saveReady() } }
    }

    private func beginSessionChange() -> Bool {
        guard begin() else {
            error = Self.busyNotice
            return false
        }
        return true
    }

    private enum SessionChange {
        case finish, restore, restoreAll, finalPass, delete

        var busy: String {
            switch self {
            case .finish, .restore, .restoreAll, .finalPass: UnsavedTranscripts.busyNotice
            case .delete: "Aria is still writing this transcription. Try again when it’s done."
            }
        }

        var historyUnavailable: String {
            switch self {
            case .finish: "Aria can’t finish this transcription until history opens. Try again later."
            case .finalPass: "Aria can’t improve this transcript until history opens. Try again later."
            case .restore: "Aria can’t restore this transcript until history opens. Try again later."
            case .restoreAll: "Aria can’t restore transcripts until history opens. Try again later."
            case .delete: "Aria can’t delete this transcription until history opens. Try again later."
            }
        }

        var otherwise: String {
            switch self {
            case .finish: "Aria couldn’t finish this transcription. Try again."
            case .finalPass: "Aria couldn’t try again. Try again later."
            case .restore: "Aria couldn’t restore this transcript. Try again."
            case .restoreAll: "Aria couldn’t restore every transcript. Try again."
            case .delete: "Aria couldn’t delete this transcription. Try again."
            }
        }
    }

    /// Also lists again, since the call may have worked before its answer was lost.
    private func show(_ failure: Error, from change: SessionChange) {
        log.error("Changing a saved session failed: \(String(describing: failure), privacy: .private)")
        switch failure as? DaemonFailure {
        case .refused(.unsavedTranscriptMissing): error = Self.sessionGoneNotice
        case .refused(.busy): error = change.busy
        case .refused(.historyUnavailable): error = change.historyUnavailable
        case .refused(.historyAudioUnavailable): error = "The audio is gone, so Aria can’t improve this transcript."
        default: error = Self.message(for: failure, otherwise: change.otherwise)
        }
        if (failure as? DaemonFailure)?.isOffline != true { spawnRefresh() }
    }

    /// Also lists again, since a restored transcript can come back unsaved.
    private func remove(sessions ids: Set<String>) {
        guard !ids.isEmpty else { return }
        listChanges += 1
        sessions.removeAll { ids.contains($0.id) }
        spawnRefresh()
    }

    private func remove(_ transcript: UnsavedTranscript) {
        listChanges += 1
        if waitingSaves[transcript.name] != nil { waitingSaves[transcript.name] = nil }
        transcripts.removeAll { $0.name == transcript.name }
    }

    /// The transcript is gone since the daemon listed it, so the list is out of date.
    private static func isGone(_ error: Error) -> Bool {
        if case .refused(.unsavedTranscriptMissing) = error as? DaemonFailure { return true }
        return false
    }

    private func showGone(_ transcript: UnsavedTranscript) {
        fail(transcript, Self.goneNotice)
        spawnRefresh()
    }

    private static func message(for error: Error, otherwise message: String) -> String {
        guard let failure = error as? DaemonFailure, failure.isOffline else { return message }
        return DaemonFailure.offlineMessage
    }
}

extension UnsavedTranscripts.Effects {
    static var live: Self {
        .init(
            list: { try await SystemTranscriptionClient.listUnsaved(seenDeadlines: $0, query: $1) },
            discard: { try await SystemTranscriptionClient.discardUnsaved($0, copied: $1) },
            read: { try await SystemTranscriptionClient.readUnsaved($0) },
            export: { transcript, destination, replacing in
                try await write(to: destination, replacing: replacing) { receive in
                    try await SystemTranscriptionClient.exportUnsaved(transcript, to: destination, receive: receive)
                }
            },
            finish: { try await SystemTranscriptionClient.finish($0) },
            restore: { try await SystemTranscriptionClient.restore($0) },
            finalPass: { try await SystemTranscriptionClient.transcript(of: $0).finalPass },
            retryFinalPass: { try await SystemTranscriptionClient.retryFinalPass(of: $0.id) },
            delete: { try await SystemTranscriptionClient.delete($0) })
    }

    /// Writes what `export` hands over at `destination`, or under a free name beside it when a file
    /// is there that `replacing` leaves out. The copy is made on that volume first, so one that
    /// fails partway leaves nothing at `destination`. Returns the SHA-256 of what it wrote.
    static func write(
        to destination: URL, replacing: Replacement = .anything,
        from export: @escaping @Sendable (_ receive: @escaping @Sendable (Data) throws -> Void) async throws -> Void
    ) async throws -> Data {
        try await Task.detached {
            let files = FileManager.default
            let scratch = try files.url(
                for: .itemReplacementDirectory, in: .userDomainMask, appropriateFor: destination, create: true)
            defer { try? files.removeItem(at: scratch) }
            let copy = scratch.appending(path: destination.lastPathComponent)
            guard
                files.createFile(
                    atPath: copy.path(percentEncoded: false), contents: nil, attributes: [.posixPermissions: 0o600])
            else { throw CocoaError(.fileWriteUnknown) }
            let written = try FileHandle(forWritingTo: copy)
            defer { try? written.close() }
            let hash = Mutex(SHA256())
            try await export { chunk in
                try written.write(contentsOf: chunk)
                hash.withLock { $0.update(data: chunk) }
            }
            try written.synchronize()
            let digest = Data(hash.withLock { $0.finalize() })
            let there = FileMark(at: destination)
            if there != nil, replacing == .anything || replacing == .only(there) {
                _ = try files.replaceItemAt(destination, withItemAt: copy)
                return digest
            }
            var place = destination
            var number = 1
            while true {
                do {
                    try files.moveItem(at: copy, to: place)
                    return digest
                } catch CocoaError.fileWriteFileExists {
                    number += 1
                    place = UnsavedTranscripts.copy(number, of: destination)
                }
            }
        }.value
    }
}
