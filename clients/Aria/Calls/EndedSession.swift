import Combine
import Foundation

@MainActor
final class EndedSession: ObservableObject, Identifiable {
    struct Effects {
        var transcript: (_ sessionID: String) async throws -> SessionTranscript
        var entry: (_ id: UInt64) async throws -> HistoryItem
        var run: PromptRunner.Effects
        var results: (_ entry: UInt64) async throws -> [PromptResult]
        var stoppedNotes: StoppedNotes
        var isSavingPower: () -> Bool = { ProcessInfo.processInfo.isLowPowerModeEnabled }
        var sleep: (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
    }

    enum Stage: Equatable {
        /// Aria finishes the text on this Mac and sends nothing.
        case finishing
        /// The text is final. It goes out once the pill has named for a while who gets it.
        case naming
        case writing
        case ready
    }

    /// What its end, or a note still owed, says of a session.
    struct End {
        let sessionID: String
        /// `nil` when history has no entry for it, as when history is off.
        let entryID: UInt64?
        /// A note owed from before Aria opened comes without one.
        var file: URL?
        let title: String
        var date = Date.now
        let notePending: Bool
    }

    struct Prompt: Equatable {
        let name: String
        /// `nil` for the note that the daemon owes after the call.
        var source: PromptSource?
    }

    private enum Pace {
        static let tryAgain = Duration.seconds(2)
        static let tries = 30
    }

    private nonisolated let end: End
    nonisolated var id: String { end.sessionID }
    var title: String { end.title }
    var endedAt: Date { end.date }
    @Published private(set) var stage = Stage.finishing
    @Published private(set) var isWaitingForPower = false
    @Published private(set) var entry: HistoryItem?
    /// `nil` when nothing is left to run, or the person stopped it.
    @Published private(set) var prompt: Prompt?
    @Published private(set) var failure: PromptRun.Failure?
    @Published private(set) var hasNote = false
    let run: PromptRunner

    /// Who the pill has named for a while, beside its Stop, as the one who gets the text. `nil`
    /// until then, and Aria sends nothing by itself meanwhile.
    var named: () -> Aria_Daemon_V1_AssistantId? = { nil }
    /// Who gets the text by the settings. `nil` until they are read.
    private let assistant: () -> Aria_Daemon_V1_AssistantId?
    /// Who got the text last.
    private(set) var writer: Aria_Daemon_V1_AssistantId?
    /// The note that failed, while another prompt runs in its place.
    private var failedNote: (prompt: Prompt, failure: PromptRun.Failure)?
    private let afterCall: () -> Prompt?
    /// The person stopped the note, so it stays stopped even while the daemon still owes it.
    private var isNoteCancelled = false
    private let effects: Effects
    private var finishing: Task<Void, Never>?
    private var refreshing: Task<Void, Never>?
    private var runChange: AnyCancellable?
    /// The daemon hasn't finished the text yet.
    private var isTextPending = false
    private var hasReadText = false
    private var failedReads = 0
    /// This only follows a note that the daemon was already writing.
    private var isJoining = false
    private var transcriptRevision = 0
    /// The newest change waits here for whoever reads the text next.
    private let changes = AsyncStream.makeStream(of: Void.self, bufferingPolicy: .bufferingNewest(1))
    /// The daemon changed this transcript since the session ended, so the live lines may hold words
    /// that were deleted.
    @Published private(set) var hasChanged = false
    /// The transcript was deleted.
    private(set) var isGone = false
    var invalidated: (EndedSession) -> Void = { _ in }

    init(
        _ end: End, afterCall: @escaping () -> Prompt?, assistant: @escaping () -> Aria_Daemon_V1_AssistantId?,
        effects: Effects
    ) {
        self.end = end
        entryID = end.entryID
        self.afterCall = afterCall
        self.assistant = assistant
        self.effects = effects
        run = PromptRunner(effects: effects.run)
        runChange = run.$result.sink { [weak self] in self?.follow($0) }
        if end.notePending { prompt = callNote }
    }

    private var isCallNote: Bool { prompt.map { $0.source == nil } ?? false }
    private func isNote(_ prompt: Prompt) -> Bool {
        prompt.source == nil || prompt.source == .builtInNote || prompt.source == afterCall()?.source
    }
    private var callNote: Prompt? { afterCall().map { Prompt(name: $0.name) } }

    private(set) var entryID: UInt64?
    var transcriptFile: URL? { entry?.transcriptFile ?? end.file }

    deinit {
        finishing?.cancel()
        refreshing?.cancel()
    }

    var note: TranscriptNote? {
        guard let prompt else { return nil }
        if let failure { return TranscriptNote(title: prompt.name, state: .failed(failure)) }
        return stage == .ready ? nil : TranscriptNote(title: prompt.name, state: .writing)
    }

    /// `isNamed` when the daemon named this session, and not just any.
    func transcriptChanged(isNamed: Bool) {
        transcriptRevision += 1
        if isNamed, !hasChanged { hasChanged = true }
        changes.continuation.yield()
        refresh(isNamed: isNamed)
    }

    /// Whether a named change can have taken words away, and not only improved or named something.
    /// It compares with the text known at the call.
    func losesWords() -> Task<Bool, Never> {
        let (before, isFinishing) = (entry?.text, stage == .finishing)
        return Task { [effects, id, entryID] in
            do {
                if isFinishing { return try await effects.transcript(id).finalPass.isPending }
                guard let entryID else { return true }
                return try await effects.entry(entryID).text != before
            } catch HistoryFailure.missing, DaemonFailure.refused(.unsavedTranscriptMissing) {
                return true
            } catch { return false }
        }
    }

    /// Copy takes the entry's text, so this reads it again. A text that the daemon never had can't
    /// be told from a deleted one, unless it is named.
    private func refresh(isNamed: Bool) {
        guard entry != nil || stage == .ready && (end.entryID != nil || hasReadText || isNamed) else { return }
        refreshing?.cancel()
        refreshing = Task { [weak self] in
            do {
                guard let saved = try await self?.savedEntry(), !Task.isCancelled else { return }
                self?.entry = saved
            } catch HistoryFailure.missing, DaemonFailure.refused(.unsavedTranscriptMissing) {
                guard !Task.isCancelled else { return }
                self?.leave()
            } catch {}
        }
    }

    private func invalidateLiveLines() {
        if !hasChanged { hasChanged = true }
        invalidated(self)
    }

    private func leave() {
        isGone = true
        finishing?.cancel()
        refreshing?.cancel()
        run.cancel()
        invalidated(self)
    }

    func powerModeChanged() {
        let isWaiting = isTextPending && effects.isSavingPower()
        if isWaiting != isWaitingForPower { isWaitingForPower = isWaiting }
    }

    /// `writer` already has the text, so the note waits for nothing.
    func start(joining writer: Aria_Daemon_V1_AssistantId? = nil) {
        guard finishing == nil else { return }
        refreshing?.cancel()
        if let writer {
            self.writer = writer
            stage = .writing
        }
        finishing = Task { [weak self] in await self?.finish(joining: writer) }
    }

    /// Takes up a note that this session gave up on but the daemon still owes, as after the daemon
    /// quit.
    func resumeNote(joining writer: Aria_Daemon_V1_AssistantId?) {
        guard !isNoteCancelled else { return refuseNote() }
        guard stage == .ready, entryID != nil else { return }
        guard let note = callNote else { return refuseNote() }
        prompt = note
        failure = nil
        failedNote = nil
        stage = .finishing
        finishing = nil
        start(joining: writer)
    }

    private func refuseNote() {
        isNoteCancelled = true
        effects.stoppedNotes.stop(id)
    }

    func cancelNote() {
        guard stage != .ready else { return }
        if isCallNote { refuseNote() }
        prompt = nil
        guard stage != .finishing else { return }
        // Else it would go on with a prompt that the person runs next.
        if stage == .naming { finishing?.cancel() }
        run.cancel()
        bringBackFailedNote()
        stage = .ready
    }

    /// Its **Try Again** outlives the other prompt.
    private func bringBackFailedNote() {
        guard let note = failedNote else { return }
        failedNote = nil
        (prompt, failure) = (note.prompt, note.failure)
    }

    func retryNote() {
        guard stage == .ready, failure != nil, let entry, let prompt else { return }
        write(prompt, on: entry, by: assistant() ?? .unspecified)
    }

    func run(_ prompt: Prompt) {
        guard stage == .ready, let entry else { return }
        if isNote(prompt) {
            failedNote = nil
        } else if let failure, let note = self.prompt, isNote(note) {
            failedNote = (note, failure)
        }
        self.prompt = prompt
        if let source = prompt.source { willRun(source) }
        write(prompt, on: entry, by: assistant() ?? .unspecified)
    }

    /// The built-in note takes the place of an owed one, so a late stop would end it. Any other
    /// prompt leaves the owed note, which then still has to be stopped.
    func willRun(_ source: PromptSource) {
        if source == .builtInNote, afterCall()?.source == source { effects.stoppedNotes.forget([id]) }
    }

    private func finish(joining joined: Aria_Daemon_V1_AssistantId?) async {
        failedReads = 0
        // Without the final text, Aria sends nothing by itself.
        if joined == nil, await !textIsFinal() { prompt = nil }
        guard !Task.isCancelled, !isGone else { return }
        await readSavedEntry()
        guard !Task.isCancelled else { return }
        var writer = joined
        if writer == nil, prompt != nil, entry != nil { stage = .naming }
        // The settings can change while the text is finished or the pill names who gets it.
        while writer == nil, prompt != nil, callNote != nil, entry != nil, !Task.isCancelled {
            writer = named()
            if writer == nil { try? await effects.sleep(Pace.tryAgain) }
        }
        guard !Task.isCancelled else { return }
        // Else the daemon sends this call once the person chooses a prompt again.
        if end.notePending, !isNoteCancelled, callNote == nil { refuseNote() }
        if prompt != nil { prompt = callNote }
        guard let prompt, let entry, let writer else {
            prompt = nil
            stage = .ready
            return
        }
        write(prompt, on: entry, by: writer, joins: joined != nil)
    }

    /// Returns `true` for a failed final pass too, since the live text is whole. Returns `false`
    /// when the text is gone or can't be read.
    private func textIsFinal() async -> Bool {
        var changes = changes.stream.makeAsyncIterator()
        // The daemon owes a note only on a text that it saves, so that one can still come.
        var canStillCome = prompt != nil
        while !Task.isCancelled {
            do {
                isTextPending = try await effects.transcript(id).finalPass.isPending
                hasReadText = true
                failedReads = 0
                powerModeChanged()
                guard isTextPending else { return true }
            } catch DaemonFailure.refused(.unsavedTranscriptMissing) {
                if hasReadText { leave() }
                guard canStillCome, !isGone else { return false }
            } catch {
                failedReads += 1
                guard failedReads < Pace.tries else { return false }
                try? await effects.sleep(Pace.tryAgain)
                continue
            }
            canStillCome = false
            await changes.next()
        }
        return false
    }

    private func savedEntry() async throws -> HistoryItem? {
        if let entryID {
            do {
                return try await effects.entry(entryID)
            } catch HistoryFailure.missing where entry == nil {
                // Rebuilt history can give a surviving session a different ID. Never reuse the old one.
                try Task.checkCancellation()
                self.entryID = nil
                invalidateLiveLines()
            }
        }
        _ = try await effects.transcript(id)
        try Task.checkCancellation()
        hasReadText = true
        return nil
    }

    private func readSavedEntry() async {
        guard entryID != nil else { return }
        let initialRevision = transcriptRevision
        while failedReads < Pace.tries, !Task.isCancelled {
            let revision = transcriptRevision
            do {
                let saved = try await savedEntry()
                guard !Task.isCancelled else { return }
                guard revision == transcriptRevision else {
                    failedReads += 1
                    continue
                }
                entry = saved
                return
            } catch HistoryFailure.missing, DaemonFailure.refused(.unsavedTranscriptMissing) {
                if !Task.isCancelled { leave() }
                return
            } catch {
                failedReads += 1
                if failedReads < Pace.tries { try? await effects.sleep(Pace.tryAgain) }
            }
        }
        guard !Task.isCancelled else { return }
        entry = nil
        if entryID != nil, initialRevision != transcriptRevision { invalidateLiveLines() }
    }

    private func write(
        _ prompt: Prompt, on entry: HistoryItem, by writer: Aria_Daemon_V1_AssistantId, joins: Bool = false
    ) {
        failure = nil
        self.writer = writer
        isJoining = joins
        stage = .writing
        run.start(
            prompt.source ?? .callNote(sessionID: id, assistant: joins ? nil : writer), named: prompt.name, on: entry)
    }

    private func follow(_ result: PromptRun?) {
        guard stage == .writing, let result else { return }
        switch result.state {
        case .running: return
        case .replied:
            hasNote = hasNote || prompt.map(isNote) ?? false
            bringBackFailedNote()
        case .failed(let failure) where failure.isOutdated && isCallNote:
            return settleNote()
        case .failed(let failure): self.failure = failure
        }
        stage = .ready
    }

    /// Another prompt's result says nothing of the note.
    private func holdNote(_ results: [PromptResult]) -> Bool {
        results.contains { $0.promptName == prompt?.name }
    }

    /// The daemon no longer owes the note, as when it wrote one while the stream was down.
    private func settleNote() {
        guard let entry = entry?.id else { return }
        Task {
            let results = try? await effects.results(entry)
            guard stage == .writing else { return }
            let isWritten = results.map(holdNote) ?? false
            if isJoining, !isWritten {
                failure = PromptRun.Failure(PromptRun.lost)
            } else {
                prompt = nil
                hasNote = hasNote || isWritten
            }
            stage = .ready
        }
    }

    /// The note can be written although its run here failed: the stream was lost, or the person ran
    /// it again from the search bar.
    func settleFailedNote() {
        guard stage == .ready, failure != nil, let note = prompt, isNote(note), let entry = entry?.id
        else { return }
        Task {
            guard let results = try? await effects.results(entry), holdNote(results), stage == .ready,
                failure != nil, prompt == note
            else { return }
            prompt = nil
            failure = nil
            hasNote = true
        }
    }
}
