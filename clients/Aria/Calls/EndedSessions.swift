import Combine
import Foundation

@MainActor
final class EndedSessions: ObservableObject {
    private static let limit = 8
    /// The daemon's storage can stay locked for a while after login.
    private static let owedNotesRetry = Duration.seconds(30)

    /// Oldest first.
    @Published private(set) var all: [EndedSession] = []
    /// What the session that started last left. `nil` until it ends, or when no transcript text remains.
    private(set) var last: EndedSession?
    var lastTranscriptInvalidated: () -> Void = {}
    /// A session started, and the stream hasn't said yet what it left.
    @Published private(set) var isAwaitingEnd = false
    private(set) var hasSeenSession = false
    @Published private(set) var transcriptEmpty = false
    /// Runs of deleted sessions, whose last events must stay out of the status pill.
    private var deletedRuns: [PromptRunner] = []
    private var changes: [EndedSession.ID: [AnyCancellable]] = [:]
    let runsChanged = PassthroughSubject<Void, Never>()
    /// The session that started last.
    private var current: String?
    private var isStreamOpen = false
    /// The name of the call each session followed at some point, until its end. One can start while
    /// another writes its last words.
    private var callNames: [String: String] = [:]
    private var powerChange: AnyCancellable?
    /// The prompt that runs after a call. `nil` runs none, and its source is `nil` until the settings
    /// are read.
    var afterCall: () -> EndedSession.Prompt? = { nil }
    /// Who gets the text by the settings. `nil` until they are read.
    var assistant: () -> Aria_Daemon_V1_AssistantId? = { nil }
    /// Who the pill has named as the one who gets that session's text.
    var named: (EndedSession.ID) -> Aria_Daemon_V1_AssistantId? = { _ in nil }
    private let effects: EndedSession.Effects
    private let owedNotes: () async throws -> [OwedNote]
    private var adopting: Task<Void, Never>?

    init(effects: EndedSession.Effects, owedNotes: @escaping () async throws -> [OwedNote] = { [] }) {
        self.effects = effects
        self.owedNotes = owedNotes
    }

    convenience init(events: DaemonEvents) {
        self.init(effects: .live, owedNotes: ChatClient.owedNotes)
        events.onSystemTranscription { [weak self] in self?.apply($0) }
        events.onChat { [weak self] event in
            for session in self?.all ?? [] { session.run.apply(event) }
        }
        events.onStreamOpened { [weak self] in
            self?.isStreamOpen = true
            self?.adoptOwedNotes()
        }
        events.onSessionTranscript { [weak self] in self?.transcriptChanged(of: $0) }
        powerChange = NotificationCenter.default.publisher(for: .NSProcessInfoPowerStateDidChange)
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                for session in self?.all ?? [] { session.powerModeChanged() }
            }
    }

    /// `nil` stands for any session.
    func transcriptChanged(of changed: String?) {
        for session in all where changed == nil || changed == session.id {
            session.transcriptChanged(isNamed: changed != nil)
        }
    }

    func session(for entry: UInt64) -> EndedSession? { all.last { $0.entry?.id == entry } }

    func shows(ticket: UInt64) -> Bool {
        (all.map(\.run) + deletedRuns).contains { $0.shows(ticket: ticket) }
    }

    var awaitsTicket: Bool { (all.map(\.run) + deletedRuns).contains(where: \.awaitsTicket) }

    func apply(_ event: Aria_Daemon_V1_SystemTranscriptionEvent?) {
        guard let event else {
            guard isStreamOpen else { return }
            isStreamOpen = false
            isAwaitingEnd = false
            transcriptChanged(of: nil)
            return
        }
        isStreamOpen = true
        let sessionID = event.sessionID
        switch event.stage {
        case .started:
            current = sessionID
            callNames[sessionID] = nil
            last = nil
            hasSeenSession = true
            isAwaitingEnd = true
            transcriptEmpty = false
        case .flowChanged where event.hasFlow: SessionFlow(event.flow).map(follow)
        case .stopped, .failed:
            let session = end(event)
            guard current == nil || sessionID == current else { return }
            isAwaitingEnd = false
            last = session
            transcriptEmpty = event.stage == .stopped && event.transcriptEmpty
        default: break
        }
    }

    private func end(_ event: Aria_Daemon_V1_SystemTranscriptionEvent) -> EndedSession? {
        let call = callNames.removeValue(forKey: event.sessionID)
        guard let file = SystemTranscriptionClient.transcriptFile(atPath: event.transcriptPath) else { return nil }
        let sessionID = event.sessionID.isEmpty ? file.deletingPathExtension().lastPathComponent : event.sessionID
        // A read of the owed notes can name the session before the stream tells of its end.
        let session =
            known(sessionID)
            ?? add(
                .init(
                    sessionID: sessionID, entryID: event.hasEntryID ? event.entryID : nil, file: file,
                    title: Self.title(isCall: call != nil, name: call),
                    notePending: event.notePending))
        session.start()
        return session
    }

    /// Also takes a session that began before Aria opened, which the stream doesn't replay.
    func follow(_ flow: SessionFlow) {
        hasSeenSession = true
        if !flow.hasEnded { current = flow.sessionID }
        if let call = flow.callName { callNames[flow.sessionID] = call }
    }

    func dismissEmptyTranscript() { transcriptEmpty = false }

    func stopAwaitingEnd() {
        if isAwaitingEnd { isAwaitingEnd = false }
    }

    func adoptOwedNotes() {
        adopting?.cancel()
        let stoppedNotes = effects.stoppedNotes
        let stopped = stoppedNotes.sessions
        adopting = Task { [weak self, owedNotes, sleep = effects.sleep] in
            var read: [OwedNote]?
            while read == nil, !Task.isCancelled {
                do { read = try await owedNotes() } catch {
                    // An older daemon has none, and one that is gone opens a new stream once it is back.
                    let failure = error as? DaemonFailure
                    if failure == .unimplemented || failure?.isOffline == true { return }
                    try? await sleep(Self.owedNotesRetry)
                }
            }
            guard let owed = read, !Task.isCancelled, let self else { return }
            for session in all where !owed.contains(where: { $0.sessionID == session.id }) {
                session.settleFailedNote()
            }
            stoppedNotes.forget(stopped.subtracting(owed.map(\.sessionID)))
            for note in owed {
                if stoppedNotes.sessions.contains(note.sessionID) {
                    stoppedNotes.stop(note.sessionID)
                } else if let known = known(note.sessionID) {
                    known.resumeNote(joining: note.writer)
                } else {
                    add(
                        .init(
                            sessionID: note.sessionID, entryID: note.entryID,
                            title: Self.title(isCall: true, name: note.callName), date: note.endedAt,
                            notePending: true)
                    ).start(joining: note.writer)
                }
            }
        }
    }

    private func known(_ sessionID: String) -> EndedSession? { all.first { $0.id == sessionID } }

    private func add(_ end: EndedSession.End) -> EndedSession {
        let sessionID = end.sessionID
        let session = EndedSession(
            end, afterCall: { [weak self] in self?.afterCall() }, assistant: { [weak self] in self?.assistant() },
            effects: effects)
        session.named = { [weak self] in self?.named(sessionID) }
        session.invalidated = { [weak self] session in
            guard let self else { return }
            if last === session { lastTranscriptInvalidated() }
            if session.isGone { remove(session.id) }
        }
        changes[sessionID] = [
            session.objectWillChange.sink { [weak self] in self?.objectWillChange.send() },
            session.run.objectWillChange.sink { [weak self] in self?.runsChanged.send() },
        ]
        all.insert(session, at: all.lastIndex { $0.endedAt <= end.date }.map { $0 + 1 } ?? 0)
        // Drops only ready sessions, since a note being written still has to land.
        while all.count > Self.limit, let index = all.firstIndex(where: { $0.stage == .ready }) {
            changes[all.remove(at: index).id] = nil
        }
        return session
    }

    private func remove(_ sessionID: String) {
        changes[sessionID] = nil
        if last?.id == sessionID { last = nil }
        if let run = known(sessionID)?.run { deletedRuns.append(run) }
        if deletedRuns.count > Self.limit { deletedRuns.removeFirst() }
        all.removeAll { $0.id == sessionID }
    }

    static func title(isCall: Bool, name: String?) -> String {
        guard isCall else { return "Transcript" }
        return SessionFlow.callTitle(for: name)
    }
}

extension EndedSession.Effects {
    @MainActor static var live: Self {
        .init(
            transcript: { try await SystemTranscriptionClient.transcript(of: $0) },
            entry: HistoryClient.effects.get,
            run: .live,
            results: HistoryClient.effects.thread, stoppedNotes: .live())
    }
}
